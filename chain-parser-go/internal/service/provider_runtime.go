package service

import (
	"context"
	"encoding/hex"
	"errors"
	"fmt"
	mathrand "math/rand/v2"
	"slices"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/rpc"
)

var ErrProviderGate = rpc.ErrProviderGate
var ErrProviderBackoff = errors.New("PROVIDER_PROBE_BACKOFF")

type ProviderRuntimeStatus struct {
	ProviderID           string
	Identity             rpc.Capability
	Head                 rpc.Capability
	HTTPHead             ingest.CatalogAnchor
	headParent           string
	HeadCheckedAt        time.Time
	CurrentHashPinned    rpc.Capability
	CurrentCodePinned    rpc.Capability
	CurrentCallPinned    rpc.Capability
	CurrentStoragePinned rpc.Capability
	CurrentControlHash   string
	Report               rpc.CapabilityReport
	Observation          rpc.ProviderObservation
	CheckedAt            time.Time
}
type ProviderSnapshot struct {
	Chain        string
	Independence rpc.CapabilityStatus // URL count never proves independent failure domains.
	Providers    []ProviderRuntimeStatus
	NextProbe    time.Time
	LastError    rpc.ErrorClass
}

// ProviderRuntime is one bounded probe actor. Refresh at startup and Run during
// the service lifetime; Snapshot is suitable for normal source status handlers.
// Capability evidence is method scoped: balance controls do not certify eth_call.
type ProviderRuntime struct {
	mu             sync.Mutex
	busy           atomic.Bool
	headBusy       atomic.Bool
	client         *rpc.Client
	chain, genesis string
	cfg            config.ProviderProbeConfig
	next           time.Time
	failures       uint
	snapshot       ProviderSnapshot
	anchorChecks   map[string]providerAnchorCheck
	conflicts      map[string]*providerConflicts
	recordingFault uint64
	normal         *runtimeSourceState
	observer       ProviderReadObserver
}

func NewProviderRuntime(client *rpc.Client, chain, genesis string, cfg config.ProviderProbeConfig) (*ProviderRuntime, error) {
	if err := cfg.Validate(chain); err != nil {
		return nil, err
	}
	if client == nil || client.HTTP == nil || genesis == "" || len(client.URLs) == 0 {
		return nil, ErrProviderGate
	}
	if len(client.Providers()) > cfg.MaxProviders {
		return nil, ingest.ErrBudget
	}
	return &ProviderRuntime{client: client, chain: chain, genesis: genesis, cfg: cfg, snapshot: ProviderSnapshot{Chain: chain, Independence: rpc.Unknown}}, nil
}
func (p *ProviderRuntime) Snapshot() ProviderSnapshot {
	p.mu.Lock()
	defer p.mu.Unlock()
	s := p.snapshot
	s.NextProbe = p.next
	s.Providers = append([]ProviderRuntimeStatus(nil), s.Providers...)
	return s
}
func (p *ProviderRuntime) Refresh(ctx context.Context) error {
	if p.normal != nil && p.normal.closed.Load() {
		return ingest.ErrClosed
	}
	if ctx.Err() != nil {
		return ctx.Err()
	}
	if !p.busy.CompareAndSwap(false, true) {
		return ingest.ErrFactoryBusy
	}
	defer p.busy.Store(false)
	p.mu.Lock()
	early := time.Now().Before(p.next)
	recordingFault := p.recordingFault
	p.mu.Unlock()
	if early {
		return ErrProviderBackoff
	}
	var result *ProviderSnapshot
	var probeErr error
	err := p.observed(ctx, ProviderReadProbe, func(observed context.Context) error {
		result, probeErr = p.collectRefresh(observed)
		if result == nil {
			return probeErr
		}
		return nil
	})
	if err != nil {
		if errors.Is(err, rpc.ErrRecordingFailed) || (result != nil && ctx.Err() == nil) {
			return p.failRecording(err)
		}
		if ctx.Err() == nil {
			p.mu.Lock()
			if p.recordingFault == recordingFault {
				p.publishRefresh(ProviderSnapshot{Chain: p.chain, Independence: rpc.Unknown, LastError: rpc.Classify(err)}, false)
			}
			p.mu.Unlock()
		}
		return err
	}
	if result == nil {
		return ErrProviderGate
	}
	if ctx.Err() != nil {
		return ctx.Err()
	}
	p.mu.Lock()
	defer p.mu.Unlock()
	if p.recordingFault != recordingFault {
		return rpc.ErrRecordingFailed
	}
	anyHealthy := slices.ContainsFunc(result.Providers, providerQualified)
	p.publishRefresh(*result, anyHealthy)
	return probeErr
}

// A remote failure is a probe result. Cancellation of the whole collection or
// a local recording failure prevents the observer from completing the capture.
func (p *ProviderRuntime) collectRefresh(ctx context.Context) (*ProviderSnapshot, error) {
	ctx, cancel := context.WithTimeout(ctx, time.Duration(p.cfg.TimeoutMS)*time.Millisecond)
	defer cancel()
	ctx = context.WithValue(ctx, runtimeProbeContextKey{}, true)
	deadline, _ := ctx.Deadline()
	historyCtx, historyCancel := context.WithTimeout(ctx, time.Until(deadline)/2)
	reports, probeErr := p.client.ProbeEVM(historyCtx, rpc.ProbeRequest{Chain: p.chain, Genesis: p.genesis, HistoricalHeight: p.cfg.HistoricalHeight, HistoricalHash: p.cfg.HistoricalHash, Account: p.cfg.Account})
	historyCancel()
	if errors.Is(probeErr, rpc.ErrRecordingFailed) {
		return nil, probeErr
	}
	byID := map[string]rpc.CapabilityReport{}
	for _, r := range reports {
		byID[r.ProviderID] = r
	}
	_, clients := p.client.ProviderClients()
	heads := map[string]ProviderRuntimeStatus{}
	for i, client := range clients {
		obs := client.Providers()[0]
		s := ProviderRuntimeStatus{ProviderID: obs.ID, Identity: rpc.Capability{Status: rpc.Unknown}, Head: rpc.Capability{Status: rpc.Unknown}, Report: byID[obs.ID], CheckedAt: time.Now().UTC()}
		endpointCtx, endpointCancel := context.WithTimeout(ctx, time.Until(deadline)/time.Duration(len(clients)-i))
		// A report proves identity on this endpoint in this refresh. ProbeEVM
		// can finish early, so endpoints without reports need their own handshake.
		var identityErr error
		if s.Report.ProviderID == "" {
			identityErr = client.VerifyEVM(endpointCtx, p.chain, p.genesis)
		}
		if identityErr != nil {
			if errors.Is(identityErr, rpc.ErrRecordingFailed) {
				endpointCancel()
				return nil, identityErr
			}
			s.Identity.Error = rpc.Classify(identityErr)
			if s.Identity.Error == rpc.IdentityMismatch {
				s.Identity.Status = rpc.NotSupported
			}
			heads[obs.ID] = s
			endpointCancel()
			continue
		}
		s.Identity.Status = rpc.Supported
		var b struct{ Number, Hash, ParentHash string }
		err := client.Call(endpointCtx, "eth_getBlockByNumber", []any{"latest", false}, &b)
		h, e := strconv.ParseUint(trimRuntimeHex(b.Number), 16, 64)
		if err == nil && (e != nil || b.Number != fmt.Sprintf("0x%x", h) || !runtimeDigest(b.Hash) || !runtimeDigest(b.ParentHash)) {
			err = errors.New("RPC_RESULT_INVALID")
		}
		if err == nil {
			s.Head.Status = rpc.Supported
			s.HeadCheckedAt = time.Now().UTC()
			s.HTTPHead = ingest.CatalogAnchor{Chain: p.chain, Height: h, Hash: b.Hash}
			s.headParent = b.ParentHash
		} else {
			s.Head.Error = rpc.Classify(err)
		}
		s.CurrentHashPinned = rpc.Capability{Status: rpc.Unknown}
		s.CurrentCodePinned = rpc.Capability{Status: rpc.Unknown}
		s.CurrentCallPinned = rpc.Capability{Status: rpc.Unknown}
		s.CurrentStoragePinned = rpc.Capability{Status: rpc.Unknown}
		if s.Head.Status == rpc.Supported {
			err = p.probeCurrent(endpointCtx, client, b.Hash, &s)
		}
		endpointCancel()
		if errors.Is(err, rpc.ErrRecordingFailed) {
			return nil, err
		}
		heads[obs.ID] = s
	}
	result := ProviderSnapshot{Chain: p.chain, Independence: rpc.Unknown, LastError: rpc.Classify(probeErr)}
	anyHealthy := false
	for _, obs := range p.client.Providers() {
		s, ok := heads[obs.ID]
		if !ok {
			s = ProviderRuntimeStatus{ProviderID: obs.ID, Identity: rpc.Capability{Status: rpc.Unknown, Error: obs.LastClass}, Head: rpc.Capability{Status: rpc.Unknown}, CheckedAt: time.Now().UTC()}
			if obs.LastClass == rpc.IdentityMismatch {
				s.Identity.Status = rpc.NotSupported
			}
		}
		if s.CurrentHashPinned.Status == "" {
			s.CurrentHashPinned.Status = rpc.Unknown
		}
		if s.CurrentCodePinned.Status == "" {
			s.CurrentCodePinned.Status = rpc.Unknown
		}
		if s.CurrentCallPinned.Status == "" {
			s.CurrentCallPinned.Status = rpc.Unknown
		}
		if s.CurrentStoragePinned.Status == "" {
			s.CurrentStoragePinned.Status = rpc.Unknown
		}
		s.Observation = obs
		if s.Report.ProviderID == "" {
			s.Report = rpc.CapabilityReport{ProviderID: obs.ID, Safe: rpc.Capability{Status: rpc.Unknown}, Finalized: rpc.Capability{Status: rpc.Unknown}, Historical: rpc.Capability{Status: rpc.Unknown}, HistoricalBlock: rpc.Capability{Status: rpc.Unknown}, HashPinned: rpc.Capability{Status: rpc.Unknown}}
		}
		result.Providers = append(result.Providers, s)
		anyHealthy = anyHealthy || providerQualified(s)
	}
	if !anyHealthy && result.LastError == "" {
		result.LastError = rpc.Unavailable
		for _, s := range result.Providers {
			if s.CurrentHashPinned.Error != "" {
				result.LastError = s.CurrentHashPinned.Error
				break
			}
			if s.CurrentCodePinned.Error != "" {
				result.LastError = s.CurrentCodePinned.Error
				break
			}
			if s.CurrentCallPinned.Error != "" {
				result.LastError = s.CurrentCallPinned.Error
				break
			}
			if s.Head.Error != "" {
				result.LastError = s.Head.Error
				break
			}
		}
	}
	if ctx.Err() != nil {
		return nil, ctx.Err()
	}
	return &result, probeErr
}

func (p *ProviderRuntime) failRecording(err error) error {
	p.mu.Lock()
	defer p.mu.Unlock()
	p.recordingFault++
	p.publishRefresh(ProviderSnapshot{Chain: p.chain, Independence: rpc.Unknown, LastError: rpc.RecordingFailed}, false)
	if errors.Is(err, rpc.ErrRecordingFailed) {
		return err
	}
	return errors.Join(rpc.ErrRecordingFailed, err)
}

// publishRefresh updates the provider state and scheduler under p.mu.
func (p *ProviderRuntime) publishRefresh(result ProviderSnapshot, anyHealthy bool) {
	delay := time.Duration(p.cfg.IntervalMS) * time.Millisecond
	if !anyHealthy {
		p.failures++
		for i := uint(1); i < p.failures && delay < time.Duration(p.cfg.MaxBackoffMS)*time.Millisecond; i++ {
			delay *= 2
		}
		maxDelay := time.Duration(p.cfg.MaxBackoffMS) * time.Millisecond
		if delay > maxDelay {
			delay = maxDelay
		}
		delay = delay/2 + time.Duration(mathrand.Int64N(int64(delay-delay/2)+1))
	} else {
		p.failures = 0
	}
	p.next = time.Now().Add(delay)
	for _, s := range result.Providers {
		if s.Head.Status == rpc.Supported {
			p.observeBranchLocked(s.ProviderID, s.HTTPHead, s.headParent, false)
		}
	}
	p.snapshot = result
	p.anchorChecks = nil
}
func providerQualified(s ProviderRuntimeStatus) bool {
	return s.Identity.Status == rpc.Supported && s.Head.Status == rpc.Supported && s.CurrentHashPinned.Status == rpc.Supported && s.CurrentCodePinned.Status == rpc.Supported && s.CurrentCallPinned.Status == rpc.Supported
}

// A full probe or a newer header cannot resolve a known fork. For each
// disputed height remember only the last hash verified by exact number.
// Empty hashes require a new read. On overflow compact the oldest heights
// into a conservative prefix rather than forgetting a rejection.
const maxProviderConflicts = 64

type providerConflicts struct {
	through   uint64
	compacted bool
	verified  map[uint64]string
}

func (c *providerConflicts) disputed(height uint64) bool {
	if c == nil {
		return false
	}
	_, found := c.verified[height]
	return found || c.compacted && height <= c.through
}

func (p *ProviderRuntime) restrictAnchorLocked(id string, height uint64, verified string) {
	if p.conflicts == nil {
		p.conflicts = make(map[string]*providerConflicts)
	}
	c := p.conflicts[id]
	if c == nil {
		c = &providerConflicts{verified: make(map[uint64]string)}
		p.conflicts[id] = c
	}
	if _, found := c.verified[height]; !found && len(c.verified) == maxProviderConflicts {
		oldest := ^uint64(0)
		for h := range c.verified {
			oldest = min(oldest, h)
		}
		delete(c.verified, oldest)
		c.through = max(c.through, oldest)
		c.compacted = true
	}
	c.verified[height] = verified
}

func (s *ProviderRuntimeStatus) conflictsAt(height uint64, hash string) bool {
	if s.Head.Status != rpc.Supported {
		return false
	}
	if s.HTTPHead.Height == height {
		return !rpc.SameEVMHash(s.HTTPHead.Hash, hash)
	}
	return s.HTTPHead.Height > 0 && s.HTTPHead.Height-1 == height && s.headParent != "" &&
		!rpc.SameEVMHash(s.headParent, hash)
}

func (p *ProviderRuntime) observeBranchLocked(id string, head ingest.CatalogAnchor, parent string, exact bool) {
	var previous ProviderRuntimeStatus
	for _, s := range p.snapshot.Providers {
		if s.ProviderID == id && s.Head.Status == rpc.Supported {
			previous = s
			break
		}
	}
	observe := func(height uint64, hash string, verified bool) {
		c := p.conflicts[id]
		if previous.conflictsAt(height, hash) ||
			c.disputed(height) && (verified || c.verified[height] != "" && !rpc.SameEVMHash(c.verified[height], hash)) {
			if !verified {
				hash = ""
			}
			p.restrictAnchorLocked(id, height, hash)
		}
	}
	if head.Height > 0 {
		observe(head.Height-1, parent, false)
	}
	observe(head.Height, head.Hash, exact)
}

func (p *ProviderRuntime) coversAnchorLocked(s ProviderRuntimeStatus, anchor ingest.CatalogAnchor) bool {
	if c := p.conflicts[s.ProviderID]; c.disputed(anchor.Height) && !rpc.SameEVMHash(c.verified[anchor.Height], anchor.Hash) {
		return false
	}
	return providerQualified(s) && time.Since(s.CheckedAt) <= time.Duration(p.cfg.MaxAgeMS)*time.Millisecond &&
		s.HTTPHead.Height >= anchor.Height && !s.conflictsAt(anchor.Height, anchor.Hash)
}

// Gate requires fresh endpoint evidence compatible with the requested anchor.
func (p *ProviderRuntime) Gate(anchor ingest.CatalogAnchor) error {
	if p.normal != nil && p.normal.closed.Load() {
		return ingest.ErrClosed
	}
	if anchor.Chain != p.chain || !runtimeDigest(anchor.Hash) || anchor.Generation == 0 {
		return ErrProviderGate
	}
	p.mu.Lock()
	defer p.mu.Unlock()
	for _, s := range p.snapshot.Providers {
		if p.coversAnchorLocked(s, anchor) {
			return nil
		}
	}
	return ErrProviderGate
}

// QualifiedClients never falls back to an endpoint which failed a control.
func (p *ProviderRuntime) QualifiedClients(anchor ingest.CatalogAnchor) []*rpc.Client {
	if p.Gate(anchor) != nil {
		return nil
	}
	eligible := map[string]bool{}
	p.mu.Lock()
	for _, s := range p.snapshot.Providers {
		eligible[s.ProviderID] = p.coversAnchorLocked(s, anchor)
	}
	p.mu.Unlock()
	_, clients := p.client.ProviderClients()
	var out []*rpc.Client
	for _, c := range clients {
		if eligible[c.Providers()[0].ID] {
			out = append(out, c)
		}
	}
	return out
}
func (p *ProviderRuntime) Run(ctx context.Context) {
	for {
		if ctx.Err() != nil {
			return
		}
		_ = p.Refresh(ctx)
		p.mu.Lock()
		delay := time.Until(p.next)
		p.mu.Unlock()
		if delay < time.Millisecond {
			delay = time.Millisecond
		}
		timer := time.NewTimer(delay)
		select {
		case <-ctx.Done():
			timer.Stop()
			return
		case <-timer.C:
		}
	}
}
func trimRuntimeHex(s string) string {
	if len(s) >= 2 && s[:2] == "0x" {
		return s[2:]
	}
	return ""
}

func (p *ProviderRuntime) probeCurrent(ctx context.Context, client *rpc.Client, hash string, state *ProviderRuntimeStatus) error {
	var err error
	state.CurrentHashPinned, state.CurrentControlHash, err = probeCurrentBalance(ctx, client, p.chain, p.cfg.Account, hash)
	if err != nil || state.CurrentHashPinned.Status != rpc.Supported {
		return err
	}
	probes := []struct {
		method string
		target any
		result *rpc.Capability
	}{
		{"eth_getCode", p.cfg.Account, &state.CurrentCodePinned},
		{"eth_call", map[string]string{"to": p.cfg.Account, "data": "0x"}, &state.CurrentCallPinned},
		{"eth_getStorageAt", p.cfg.Account, &state.CurrentStoragePinned},
	}
	for _, probe := range probes {
		*probe.result, err = probeCurrentMethod(ctx, client, probe.method, probe.target, hash, state.CurrentControlHash)
		if err != nil {
			return err
		}
	}
	return nil
}

// Current controls have their own budget after the historical attempt. Old
// archive availability is never a prerequisite for the online capability gate.
func probeCurrentBalance(ctx context.Context, client *rpc.Client, chain, account, hash string) (rpc.Capability, string, error) {
	unknown := rpc.Capability{Status: rpc.Unknown}
	var value string
	err := client.Call(ctx, "eth_getBalance", []any{account, map[string]any{"blockHash": hash, "requireCanonical": true}}, &value)
	if errors.Is(err, rpc.ErrRecordingFailed) {
		return unknown, "", err
	}
	if err != nil {
		unknown.Error = rpc.Classify(err)
		return unknown, "", nil
	}
	if !runtimeQuantity(value) {
		unknown.Error = rpc.InvalidResponse
		return unknown, "", nil
	}
	control, err := client.BlockHashControl(ctx, rpc.BlockHashControlRequest{
		Chain: chain, Purpose: rpc.CurrentStateControl, AnchorHash: hash, Target: account,
	})
	if err != nil {
		if errors.Is(err, rpc.ErrRecordingFailed) {
			return unknown, "", err
		}
		return unknown, "", nil
	}
	var negative string
	err = client.Call(ctx, "eth_getBalance", []any{account, map[string]any{"blockHash": control, "requireCanonical": true}}, &negative)
	if errors.Is(err, rpc.ErrRecordingFailed) {
		return unknown, control, err
	}
	if err == nil {
		unknown.Error = rpc.InvalidResponse
		return unknown, control, nil
	}
	if !rpc.IsMissingBlockControl(err) {
		unknown.Error = rpc.Classify(err)
		if unknown.Error == rpc.Unsupported || unknown.Error == rpc.InvalidRequest {
			unknown.Status = rpc.NotSupported
		}
		return unknown, control, nil
	}
	return rpc.Capability{Status: rpc.Supported}, control, nil
}
func runtimeQuantity(value string) bool {
	if len(value) < 3 || !strings.HasPrefix(value, "0x") || len(value) > 3 && value[2] == '0' {
		return false
	}
	for _, c := range value[2:] {
		if !(c >= '0' && c <= '9' || c >= 'a' && c <= 'f') {
			return false
		}
	}
	return true
}

// providerAnchorCheck is bounded to one item per configured endpoint. Fast
// checks never renew CheckedAt: identity and capability controls still expire.
type providerAnchorCheck struct {
	Anchor    ingest.CatalogAnchor
	CheckedAt time.Time
	RetryAt   time.Time
	Error     error
}

// VerifyAnchor verifies one exact HTTP block on an endpoint with fresh positive
// identity/current selector evidence. It advances head eligibility without any
// chainId, safe/finalized or historical probes, even inside the full-probe
// interval. One total timeout and a nonqueued actor bound work and concurrency.
func (p *ProviderRuntime) VerifyAnchor(ctx context.Context, a ingest.CatalogAnchor) error {
	if p.normal != nil && p.normal.closed.Load() {
		return ingest.ErrClosed
	}
	if ctx.Err() != nil {
		return ctx.Err()
	}
	if a.Chain != p.chain || a.Generation == 0 || !runtimeDigest(a.Hash) {
		return ErrProviderGate
	}
	if !p.headBusy.CompareAndSwap(false, true) {
		return ingest.ErrFactoryBusy
	}
	defer p.headBusy.Store(false)
	ctx, cancel := context.WithTimeout(ctx, time.Duration(p.cfg.TimeoutMS)*time.Millisecond)
	defer cancel()
	snapshot := p.Snapshot()
	eligible := map[string]bool{}
	for _, s := range snapshot.Providers {
		if s.Identity.Status == rpc.Supported && s.CurrentHashPinned.Status == rpc.Supported && s.CurrentCodePinned.Status == rpc.Supported && s.CurrentCallPinned.Status == rpc.Supported && time.Since(s.CheckedAt) <= time.Duration(p.cfg.MaxAgeMS)*time.Millisecond {
			eligible[s.ProviderID] = true
		}
	}
	_, clients := p.client.ProviderClients()
	clients = slices.DeleteFunc(clients, func(client *rpc.Client) bool {
		return !eligible[client.Providers()[0].ID]
	})
	deadline, _ := ctx.Deadline()
	last := error(ErrProviderGate)
	for i, client := range clients {
		obs := client.Providers()[0]
		p.mu.Lock()
		cached, exists := p.anchorChecks[obs.ID]
		p.mu.Unlock()
		sameAnchor := exists && cached.Anchor.Chain == a.Chain &&
			cached.Anchor.Height == a.Height && rpc.SameEVMHash(cached.Anchor.Hash, a.Hash)
		if sameAnchor && cached.Error == nil && time.Since(cached.CheckedAt) < time.Second {
			return p.Gate(a)
		}
		if sameAnchor && time.Now().Before(cached.RetryAt) {
			last = cached.Error
			continue
		}
		var b struct{ Number, Hash, ParentHash string }
		number := fmt.Sprintf("0x%x", a.Height)
		verified := false
		err := p.observed(ctx, ProviderReadAnchor, func(observed context.Context) error {
			remaining := time.Until(deadline)
			if observeDeadline, ok := observed.Deadline(); ok {
				remaining = min(remaining, time.Until(observeDeadline))
			}
			readCtx, cancelRead := context.WithTimeout(observed, remaining/time.Duration(len(clients)-i))
			defer cancelRead()
			if err := client.Call(readCtx, "eth_getBlockByNumber", []any{number, false}, &b); err != nil {
				return err
			}
			if b.Number != number || !runtimeDigest(b.Hash) || !runtimeDigest(b.ParentHash) || !rpc.SameEVMHash(b.Hash, a.Hash) {
				return ingest.ErrFactoryStale
			}
			verified = true
			return nil
		})
		if errors.Is(err, rpc.ErrRecordingFailed) || (err != nil && verified && ctx.Err() == nil) {
			return p.failRecording(err)
		}
		if ctx.Err() != nil {
			return ctx.Err()
		}
		if err == nil && !verified {
			err = ErrProviderGate
		}
		now := time.Now().UTC()
		p.mu.Lock()
		evidenceValid := false
		for _, live := range p.snapshot.Providers {
			if live.ProviderID == obs.ID && live.Identity.Status == rpc.Supported && live.CurrentHashPinned.Status == rpc.Supported && live.CurrentCodePinned.Status == rpc.Supported && live.CurrentCallPinned.Status == rpc.Supported && time.Since(live.CheckedAt) <= time.Duration(p.cfg.MaxAgeMS)*time.Millisecond {
				evidenceValid = true
				break
			}
		}
		if err == nil && !evidenceValid {
			p.mu.Unlock()
			return ErrProviderGate
		}
		if p.anchorChecks == nil {
			p.anchorChecks = map[string]providerAnchorCheck{}
		}
		check := providerAnchorCheck{Anchor: a, CheckedAt: now, Error: err}
		if err != nil {
			delay := time.Duration(p.cfg.IntervalMS) * time.Millisecond
			if delay > time.Second {
				delay = time.Second
			}
			check.RetryAt = now.Add(delay)
			p.snapshot.LastError = rpc.Classify(err)
		}
		p.anchorChecks[obs.ID] = check
		if err == nil {
			p.observeBranchLocked(obs.ID, a, b.ParentHash, true)
		} else if errors.Is(err, ingest.ErrFactoryStale) && b.Number == number &&
			runtimeDigest(b.Hash) && !rpc.SameEVMHash(b.Hash, a.Hash) {
			p.restrictAnchorLocked(obs.ID, a.Height, "")
		}
		for i := range p.snapshot.Providers {
			if p.snapshot.Providers[i].ProviderID != obs.ID {
				continue
			}
			s := &p.snapshot.Providers[i]
			s.Observation = client.Providers()[0]
			if err == nil {
				if a.Height >= s.HTTPHead.Height || s.conflictsAt(a.Height, a.Hash) {
					s.HTTPHead = a
					s.HTTPHead.Generation = 0
					s.headParent = b.ParentHash
					s.HeadCheckedAt = now
				}
				s.Head = rpc.Capability{Status: rpc.Supported}
			} else {
				s.Head = rpc.Capability{Status: rpc.Unknown, Error: rpc.Classify(err)}
				// A later successful read of an older block must not revive
				// the previous high-water mark after this endpoint failed.
				s.HTTPHead = ingest.CatalogAnchor{}
				s.headParent = ""
				s.HeadCheckedAt = time.Time{}
			}
		}
		p.mu.Unlock()
		if err == nil {
			return nil
		}
		last = err
		if ctx.Err() != nil {
			return ctx.Err()
		}
	}
	if last == nil {
		return ErrProviderGate
	}
	return last
}

type runtimeProbeContextKey struct{}

func probeCurrentMethod(ctx context.Context, client *rpc.Client, method string, target any, hash, control string) (rpc.Capability, error) {
	result := rpc.Capability{Status: rpc.Unknown}
	params := func(block string) []any {
		selector := map[string]any{"blockHash": block, "requireCanonical": true}
		if method == "eth_getStorageAt" {
			return []any{target, "0x0", selector}
		}
		return []any{target, selector}
	}
	var value string
	err := client.Call(ctx, method, params(hash), &value)
	if errors.Is(err, rpc.ErrRecordingFailed) {
		return result, err
	}
	if err == nil {
		if len(value) < 2 || !strings.HasPrefix(value, "0x") {
			err = errors.New("RPC_RESULT_INVALID")
		} else {
			_, err = hex.DecodeString(value[2:])
			if err == nil && method == "eth_getStorageAt" && len(value) != 66 {
				err = errors.New("RPC_RESULT_INVALID")
			}
		}
	}
	if err != nil {
		result.Error = rpc.Classify(err)
		if result.Error == rpc.Unsupported || result.Error == rpc.InvalidRequest {
			result.Status = rpc.NotSupported
		}
		return result, nil
	}
	var negative string
	err = client.Call(ctx, method, params(control), &negative)
	if errors.Is(err, rpc.ErrRecordingFailed) {
		return result, err
	}
	if err == nil {
		result.Error = rpc.InvalidResponse
		return result, nil
	}
	if !rpc.IsMissingBlockControl(err) {
		result.Error = rpc.Classify(err)
		return result, nil
	}
	return rpc.Capability{Status: rpc.Supported}, nil
}

type ProviderReadPurpose string

const (
	ProviderReadProbe  ProviderReadPurpose = "probe"
	ProviderReadAnchor ProviderReadPurpose = "anchor"
)

type ProviderReadObserver func(context.Context, ProviderReadPurpose, func(context.Context) error) error

// SetObserver is optional and carries no Service dependency. Normal services
// register raw responsibility; standalone probes run the same operation directly.
func (p *ProviderRuntime) SetObserver(observer ProviderReadObserver) {
	p.mu.Lock()
	p.observer = observer
	p.mu.Unlock()
}
func (p *ProviderRuntime) observed(ctx context.Context, purpose ProviderReadPurpose, operation func(context.Context) error) error {
	p.mu.Lock()
	observer := p.observer
	p.mu.Unlock()
	if observer == nil {
		return operation(ctx)
	}
	return observer(ctx, purpose, operation)
}
