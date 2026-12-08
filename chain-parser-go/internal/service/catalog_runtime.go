package service

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"maps"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/cockroachdb/pebble"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/rpc"
)

// CatalogFence must come from the durable chain owner, never a request body.
// The chain actor must compare it again when incorporating Configs into a scope
// prepared/journal transaction. This separate DB is not a journal commit.
type CatalogFence struct{ Assignment, WriterEpoch, CanonicalEpoch, Generation uint64 }

func catalogFenceFollows(a, b CatalogFence) bool {
	return a.Assignment > 0 && a.WriterEpoch > 0 && a.CanonicalEpoch > 0 && a.Generation > 0 && a.Assignment >= b.Assignment && a.WriterEpoch >= b.WriterEpoch && a.CanonicalEpoch >= b.CanonicalEpoch && a.Generation >= b.Generation
}

type RuntimeCatalogEntry struct {
	TemplateBinding *V3TemplateBinding `json:"template_binding,omitempty"`
	Admission       ingest.PoolAdmission
	Config          config.PoolConfig
	Pool            domain.Pool
}
type RuntimeCatalogSnapshot struct {
	Namespace ingest.CatalogNamespace
	Fence     CatalogFence
	Anchor    ingest.CatalogAnchor
	Revision  uint64
	Ready     bool
	LastError string
	Coverage  string // bounded creation events, not an exhaustive market directory
	Entries   []RuntimeCatalogEntry
}
type CatalogRuntimeOptions struct {
	OPOriginProofFile string
	OPOriginMaxAgeMS  uint64
	Path              string
	Chain             config.Chain
	Config            config.DynamicCatalogConfig
	Client            *rpc.Client
	HistoryClient     *rpc.Client
	Providers         *ProviderRuntime
	Archive           *ingest.Archive
	// When nil, the built-in HTTP receipt-root verifier is used. An override
	// for another chain must bind the exact receipt/log set to archived HTTP bytes and
	// the chain's receipt integrity rule. A caller's event assertion is insufficient.
	VerifyBlock func(context.Context, ingest.FactoryBlock) error
	// CheckFence checks current durable owner/session state. It must not reenter
	// this catalog. Final scope publication remains under the chain actor's fence.
	CheckFence func(context.Context, CatalogFence) error
}
type catalogSavedBlock struct {
	Namespace ingest.CatalogNamespace
	Block     ingest.FactoryBlock
}
type catalogDisk struct {
	RebuildRequired bool
	Version         int
	Chain           string
	Fence           CatalogFence
	Revision        uint64
	Blocks          []catalogSavedBlock
	Revoked         []string
	Online, History []RuntimeCatalogEntry
}
type catalogEnvelope struct {
	Digest string
	Data   json.RawMessage
}

var ErrCatalogRebuildRequired = errors.New("CATALOG_REBUILD_REQUIRED")

var catalogKey = []byte("runtime-catalog/v1")
var catalogReleaseKey = []byte("runtime-catalog/releases/v1")

// CatalogRuntime owns a bounded Pebble hint directory. Restart never publishes
// saved numeric state: Begin replays archived proofs and Revalidate rereads H.
// Mutations are nonqueued; Revoke cancels an in-flight actor immediately.
type CatalogRuntime struct {
	mu                      sync.Mutex
	busy                    atomic.Bool
	options                 CatalogRuntimeOptions
	db                      *pebble.DB
	disk                    catalogDisk
	revision                uint64
	active, closed, blocked bool
	onlineChecked           bool
	anchor                  ingest.CatalogAnchor
	discovery               *ingest.FactoryDiscovery
	candidates              map[ingest.CatalogNamespace]map[string]ingest.FactoryCandidate
	staged                  map[string]RuntimeCatalogEntry
	historicalEpoch         map[string]uint64
	historicalRetry         int
	historicalRecheck       int
	historicalSealTurn      bool
	client                  *rpc.Client
	failedProvider          string
	cancel                  context.CancelFunc
	online, history         RuntimeCatalogSnapshot
}

func OpenCatalogRuntime(o CatalogRuntimeOptions) (*CatalogRuntime, error) {
	if err := o.Config.Validate(o.Chain.Key); err != nil {
		return nil, err
	}
	if o.Path == "" || o.Client == nil || o.Providers == nil || o.Archive == nil || o.CheckFence == nil {
		return nil, errors.New("CATALOG_RUNTIME_OPTIONS_INVALID")
	}
	if o.Providers.client != o.Client || o.Providers.chain != o.Chain.Key || o.Providers.genesis != o.Chain.Genesis {
		return nil, errors.New("CATALOG_PROVIDER_BINDING_INVALID")
	}
	// Detach slices owned by configuration reload callers.
	o.Config.Sources = append([]config.FactoryDeployment(nil), o.Config.Sources...)
	for i := range o.Config.Sources {
		if profile := o.Config.Sources[i].PoolTemplate; profile != nil {
			copy := *profile
			o.Config.Sources[i].PoolTemplate = &copy
		}
		if policy := o.Config.Sources[i].PancakeBscLm; policy != nil {
			copy := *policy
			copy.TokenCodeSHA256 = maps.Clone(policy.TokenCodeSHA256)
			o.Config.Sources[i].PancakeBscLm = &copy
		}
		if policy := o.Config.Sources[i].Slipstream; policy != nil {
			copy := *policy
			copy.TokenCodeSHA256 = maps.Clone(policy.TokenCodeSHA256)
			copy.Origins = append([]string(nil), policy.Origins...)
			o.Config.Sources[i].Slipstream = &copy
		}
		if policy := o.Config.Sources[i].Lfj; policy != nil {
			copy := *policy
			copy.TokenCodeSHA256 = maps.Clone(policy.TokenCodeSHA256)
			o.Config.Sources[i].Lfj = &copy
		}
	}

	absolute, err := filepath.Abs(o.Path)
	if err != nil {
		return nil, err
	}
	o.Path = absolute
	db, err := pebble.Open(o.Path, &pebble.Options{})
	if err != nil {
		return nil, err
	}
	r := &CatalogRuntime{options: o, db: db, disk: catalogDisk{Version: 1, Chain: o.Chain.Key}}
	raw, closer, err := db.Get(catalogKey)
	if err == nil {
		if int64(len(raw)) > o.Config.MaxBytes {
			_ = closer.Close()
			_ = db.Close()
			return nil, ingest.ErrBudget
		}
		var e catalogEnvelope
		err = json.Unmarshal(raw, &e)
		if err == nil {
			sum := sha256.Sum256(e.Data)
			if hex.EncodeToString(sum[:]) != e.Digest {
				err = ingest.ErrCorrupt
			} else {
				err = json.Unmarshal(e.Data, &r.disk)
			}
		}
		_ = closer.Close()
	} else if errors.Is(err, pebble.ErrNotFound) {
		err = nil
	}
	if err == nil && (r.disk.Version != 1 || r.disk.Chain != o.Chain.Key || len(r.disk.Blocks) > o.Config.MaxCandidates || len(r.disk.Revoked) > o.Config.MaxCandidates || len(r.disk.Online)+len(r.disk.History) > o.Config.MaxPools) {
		err = ingest.ErrCorrupt
	}
	if err != nil {
		_ = db.Close()
		return nil, err
	}
	r.revision = r.disk.Revision
	r.blocked = r.disk.RebuildRequired
	if err = r.flushRevokedPinsLocked(); err != nil {
		_ = db.Close()
		return nil, err
	}
	if !r.blocked {
		for _, saved := range r.disk.Blocks {
			if saved.Namespace != ingest.CatalogOnline && saved.Namespace != ingest.CatalogHistory {
				_ = db.Close()
				return nil, ingest.ErrCorrupt
			}
			if err = o.Archive.PinRaw(saved.Block.Raw, r.pinReference(saved.Namespace, saved.Block.Anchor.Hash)); err != nil {
				_ = db.Close()
				return nil, err
			}
		}
	}
	r.emptySnapshotsLocked()
	return r, nil
}
func runtimeDigest(s string) bool {
	if len(s) != 66 || !strings.HasPrefix(s, "0x") {
		return false
	}
	_, err := hex.DecodeString(s[2:])
	return err == nil && strings.Trim(s[2:], "0") != ""
}
func (r *CatalogRuntime) emptySnapshotsLocked() {
	r.onlineChecked = false
	r.online = RuntimeCatalogSnapshot{Namespace: ingest.CatalogOnline, Fence: r.disk.Fence, Revision: r.revision, Coverage: "bounded-verified-creation-events"}
	r.history = RuntimeCatalogSnapshot{Namespace: ingest.CatalogHistory, Fence: r.disk.Fence, Revision: r.revision, Coverage: "bounded-verified-creation-events"}
	r.online.LastError = "CATALOG_REVALIDATION_REQUIRED"
	r.history.LastError = "CATALOG_REVALIDATION_REQUIRED"
}
func (r *CatalogRuntime) saveLocked() error {
	raw, err := r.encodeLocked()
	if err != nil {
		return err
	}
	return r.db.Set(catalogKey, raw, pebble.Sync)
}

func (r *CatalogRuntime) encodeLocked() ([]byte, error) {
	data, err := json.Marshal(r.disk)
	if err != nil {
		return nil, err
	}
	sum := sha256.Sum256(data)
	raw, err := json.Marshal(catalogEnvelope{hex.EncodeToString(sum[:]), data})
	if err != nil {
		return nil, err
	}
	if int64(len(raw)) > r.options.Config.MaxBytes {
		return nil, ingest.ErrBudget
	}
	return raw, nil
}
func (r *CatalogRuntime) revoked(hash string) bool {
	r.mu.Lock()
	defer r.mu.Unlock()
	return r.revokedLocked(hash)
}
func (r *CatalogRuntime) revokedLocked(hash string) bool {
	for _, h := range r.disk.Revoked {
		if strings.EqualFold(h, hash) {
			return true
		}
	}
	return false
}
func (r *CatalogRuntime) operation(ctx context.Context) (context.Context, func(), uint64, error) {
	if ctx.Err() != nil {
		return nil, nil, 0, ctx.Err()
	}
	if !r.busy.CompareAndSwap(false, true) {
		return nil, nil, 0, ingest.ErrFactoryBusy
	}
	ctx, cancel := context.WithTimeout(ctx, time.Duration(r.options.Config.TimeoutMS)*time.Millisecond)
	r.mu.Lock()
	if r.closed || r.blocked {
		err := ingest.ErrClosed
		if r.blocked {
			err = ErrCatalogRebuildRequired
		}
		r.mu.Unlock()
		cancel()
		r.busy.Store(false)
		return nil, nil, 0, err
	}
	revision := r.revision
	r.cancel = cancel
	r.mu.Unlock()
	return ctx, func() { cancel(); r.mu.Lock(); r.cancel = nil; r.mu.Unlock(); r.busy.Store(false) }, revision, nil
}
func (r *CatalogRuntime) check(ctx context.Context, revision uint64) error {
	if ctx.Err() != nil {
		return ctx.Err()
	}
	r.mu.Lock()
	valid := !r.closed && !r.blocked && r.active && revision == r.revision
	f := r.disk.Fence
	r.mu.Unlock()
	if !valid {
		return ingest.ErrFactoryStale
	}
	return r.options.CheckFence(ctx, f)
}

// Begin revokes any old visible catalog before checking the new anchor. Failure
// leaves no ready catalog. Existing saved blocks remain replayable hints only.
func (r *CatalogRuntime) Begin(ctx context.Context, anchor ingest.CatalogAnchor, f CatalogFence) error {
	ctx, done, _, err := r.operation(ctx)
	if err != nil {
		return err
	}
	defer done()
	return r.begin(ctx, anchor, f)
}

func (r *CatalogRuntime) begin(ctx context.Context, anchor ingest.CatalogAnchor, f CatalogFence) error {
	r.mu.Lock()
	if !catalogFenceFollows(f, r.disk.Fence) || anchor.Generation != f.Generation || anchor.Chain != r.options.Chain.Key || !runtimeDigest(anchor.Hash) || r.revokedLocked(anchor.Hash) {
		r.mu.Unlock()
		return ingest.ErrFactoryStale
	}
	r.revision++
	revision := r.revision
	r.active = false
	r.disk.Fence = f
	r.disk.Revision = revision
	r.disk.Online = nil
	r.disk.History = nil
	r.emptySnapshotsLocked()
	err := r.saveLocked()
	if err != nil {
		r.blocked = true
		r.mu.Unlock()
		return err
	}
	blocks := append([]catalogSavedBlock(nil), r.disk.Blocks...)
	r.mu.Unlock()
	if err = r.options.CheckFence(ctx, f); err != nil {
		return err
	}
	client, err := r.selectAnchorClient(ctx, anchor)
	if err != nil {
		return err
	}
	candidates := map[ingest.CatalogNamespace]map[string]ingest.FactoryCandidate{ingest.CatalogOnline: {}, ingest.CatalogHistory: {}}
	staged := map[string]RuntimeCatalogEntry{}
	discovery, err := r.makeDiscovery(client, revision, staged)
	if err != nil {
		return err
	}
	sort.SliceStable(blocks, func(i, j int) bool {
		return blocks[i].Namespace == ingest.CatalogOnline && blocks[j].Namespace != ingest.CatalogOnline
	})
	var historyCtx context.Context
	historyError := ""
	for _, saved := range blocks {
		if saved.Namespace != ingest.CatalogOnline && saved.Namespace != ingest.CatalogHistory {
			return ingest.ErrCorrupt
		}
		if r.revoked(saved.Block.Anchor.Hash) {
			continue
		}
		replayCtx := ctx
		if saved.Namespace == ingest.CatalogHistory {
			if historyError != "" {
				continue
			}
			if historyCtx == nil {
				var cancel context.CancelFunc
				historyCtx, cancel = r.historyContext(ctx)
				defer cancel()
			}
			replayCtx = historyCtx
		}
		found, e := discovery.Discover(replayCtx, saved.Block)
		if e != nil {
			if historicalFactoryRaw(saved.Block.Raw) && ctx.Err() == nil {
				continue // Requalification remains pending with the sealed block retained.
			}
			if saved.Namespace == ingest.CatalogHistory && ctx.Err() == nil {
				historyError = e.Error()
				candidates[ingest.CatalogHistory] = map[string]ingest.FactoryCandidate{}
				continue
			}
			r.noteProviderFailure(revision, client, e)
			return e
		}
		for _, c := range found {
			candidates[saved.Namespace][c.ID] = c
		}
	}
	if ctx.Err() != nil {
		return ctx.Err()
	}
	if err = r.options.CheckFence(ctx, f); err != nil {
		return err
	}
	r.mu.Lock()
	defer r.mu.Unlock()
	if revision != r.revision || r.closed {
		return ingest.ErrFactoryStale
	}
	r.anchor = anchor
	r.client = client
	r.discovery = discovery
	r.candidates = candidates
	r.staged = staged
	r.history.LastError = historyError
	r.active = true
	return nil
}

// Discover is the only candidate ingress. No scope graph consumes this result.
func (r *CatalogRuntime) Discover(ctx context.Context, namespace ingest.CatalogNamespace, b ingest.FactoryBlock) ([]ingest.FactoryCandidate, error) {
	ctx, done, revision, err := r.operation(ctx)
	if err != nil {
		return nil, err
	}
	defer done()
	return r.discover(ctx, namespace, b, revision)
}
func (r *CatalogRuntime) discover(ctx context.Context, namespace ingest.CatalogNamespace, b ingest.FactoryBlock, revision uint64) ([]ingest.FactoryCandidate, error) {
	var err error
	if namespace != ingest.CatalogOnline && namespace != ingest.CatalogHistory {
		return nil, ingest.ErrFactoryCandidate
	}
	if err = r.check(ctx, revision); err != nil {
		return nil, err
	}
	if r.revoked(b.Anchor.Hash) {
		return nil, ingest.ErrFactoryStale
	}
	r.mu.Lock()
	d := r.discovery
	client := r.client
	r.mu.Unlock()
	candidates, err := d.Discover(ctx, b)
	if err != nil {
		if namespace == ingest.CatalogOnline && r.noteProviderFailure(revision, client, err) {
			r.failAdmission(revision, namespace)
		}
		return nil, err
	}
	if len(candidates) == 0 {
		return candidates, nil
	}
	if err = r.check(ctx, revision); err != nil {
		return nil, err
	}
	r.mu.Lock()
	defer r.mu.Unlock()
	if revision != r.revision || !r.active {
		return nil, ingest.ErrFactoryStale
	}
	if err = r.rememberFactoryBlockLocked(namespace, b); err != nil {
		return nil, err
	}
	for _, c := range candidates {
		r.candidates[namespace][c.ID] = c
	}
	return candidates, nil
}

// rememberFactoryBlockLocked retains creation evidence independently of any
// published pool state. The caller holds mu and has verified the block.
func (r *CatalogRuntime) rememberFactoryBlockLocked(namespace ingest.CatalogNamespace, b ingest.FactoryBlock) error {
	for _, saved := range r.disk.Blocks {
		if saved.Namespace == namespace && saved.Block.Anchor == b.Anchor {
			return nil
		}
	}
	oldBlocks := r.disk.Blocks
	if len(oldBlocks) >= r.options.Config.MaxCandidates {
		return ingest.ErrBudget
	}
	// Serialize and decode to sever receipt/log/topic slice ownership.
	encoded, err := json.Marshal(b)
	if err != nil {
		return err
	}
	if int64(len(encoded)) > r.options.Config.MaxBytes {
		return ingest.ErrBudget
	}
	var detached ingest.FactoryBlock
	if err = json.Unmarshal(encoded, &detached); err != nil {
		return err
	}
	r.disk.Blocks = append(append([]catalogSavedBlock(nil), oldBlocks...), catalogSavedBlock{namespace, detached})
	raw, err := r.encodeLocked()
	if err != nil {
		r.disk.Blocks = oldBlocks
		return err
	}
	if err = r.options.Archive.PinRaw(b.Raw, r.pinReference(namespace, b.Anchor.Hash)); err != nil {
		r.disk.Blocks = oldBlocks
		return err
	}
	if err = r.db.Set(catalogKey, raw, pebble.Sync); err != nil {
		// A failed sync may have written the entry. Keep its raw pin.
		r.disk.Blocks = oldBlocks
		return err
	}
	return nil
}
func (r *CatalogRuntime) Admit(ctx context.Context, namespace ingest.CatalogNamespace, candidates []ingest.FactoryCandidate) error {
	ctx, done, revision, err := r.operation(ctx)
	if err != nil {
		return err
	}
	defer done()
	return r.admit(ctx, namespace, candidates, revision)
}

func (r *CatalogRuntime) admit(ctx context.Context, namespace ingest.CatalogNamespace, candidates []ingest.FactoryCandidate, revision uint64) error {
	if err := r.check(ctx, revision); err != nil {
		r.failAdmission(revision, namespace)
		return err
	}
	if len(candidates) > r.options.Config.MaxCandidates {
		return ingest.ErrBudget
	}
	r.mu.Lock()
	d := r.discovery
	client := r.client
	anchor := r.anchor
	for _, c := range candidates {
		if got, ok := r.candidates[namespace][c.ID]; !ok || got != c {
			r.mu.Unlock()
			return ingest.ErrFactoryCandidate
		}
	}
	r.mu.Unlock()
	if len(candidates) == 0 {
		return ingest.ErrFactoryCandidate
	}
	err := d.Admit(ctx, namespace, anchor, candidates)
	if err != nil {
		if namespace == ingest.CatalogOnline {
			r.noteProviderFailure(revision, client, err)
		}
		r.failAdmission(revision, namespace)
		return err
	}
	err = r.check(ctx, revision)
	if err != nil {
		r.failAdmission(revision, namespace)
		return err
	}
	if namespace == ingest.CatalogOnline {
		r.mu.Lock()
		defer r.mu.Unlock()
		if revision != r.revision || !r.active || r.closed {
			return ingest.ErrFactoryStale
		}
		r.onlineChecked = true
		if !r.online.Ready {
			r.online.LastError = "CATALOG_NO_INITIALIZED_POOL"
		}
	}
	return nil
}
func (r *CatalogRuntime) failAdmission(revision uint64, namespace ingest.CatalogNamespace) {
	r.mu.Lock()
	defer r.mu.Unlock()
	if revision != r.revision || r.closed {
		return
	}
	if namespace == ingest.CatalogHistory {
		r.disk.History = nil
		r.history.Ready = false
		r.history.Entries = nil
		r.history.LastError = "CATALOG_HISTORY_ADMISSION_FAILED"
	} else {
		r.active = false
		r.disk.Online = nil
		r.disk.History = nil
		r.emptySnapshotsLocked()
		r.online.LastError = "CATALOG_ONLINE_ADMISSION_FAILED"
	}
	if r.saveLocked() != nil {
		r.blocked = true
	}
}

// Revalidate performs restart recovery: archived event proofs are checked in
// Begin, then every candidate is admitted against one current HTTP anchor.
func (r *CatalogRuntime) Revalidate(ctx context.Context, anchor ingest.CatalogAnchor, f CatalogFence) error {
	ctx, done, _, err := r.operation(ctx)
	if err != nil {
		return err
	}
	defer done()
	if err := r.begin(ctx, anchor, f); err != nil {
		return err
	}
	r.mu.Lock()
	revision := r.revision
	r.mu.Unlock()
	for _, ns := range []ingest.CatalogNamespace{ingest.CatalogOnline, ingest.CatalogHistory} {
		r.mu.Lock()
		var candidates []ingest.FactoryCandidate
		for _, c := range r.candidates[ns] {
			candidates = append(candidates, c)
		}
		r.mu.Unlock()
		sort.Slice(candidates, func(i, j int) bool { return candidates[i].ID < candidates[j].ID })
		if len(candidates) > 0 {
			admitCtx, cancel := ctx, func() {}
			if ns == ingest.CatalogHistory {
				admitCtx, cancel = r.historyContext(ctx)
			}
			err := r.admit(admitCtx, ns, candidates, revision)
			cancel()
			if err != nil {
				if ns == ingest.CatalogHistory {
					r.mu.Lock()
					if r.revision == revision && !r.closed {
						r.history.LastError = err.Error()
					}
					r.mu.Unlock()
					continue
				}
				// Admission can fail before the discovery service runs, for
				// example when the recovered candidates exceed today's limit.
				r.mu.Lock()
				active := r.active && r.revision == revision
				r.mu.Unlock()
				if active {
					r.failAdmission(revision, ns)
				}
				return err
			}
		}
	}
	return ctx.Err()
}

func (r *CatalogRuntime) historyContext(ctx context.Context) (context.Context, context.CancelFunc) {
	budget := time.Duration(r.options.Config.TimeoutMS) * time.Millisecond / 4
	if deadline, ok := ctx.Deadline(); ok {
		// Preserve time for the online fence and publication after optional history.
		budget = min(budget, time.Until(deadline)/4)
	}
	return context.WithTimeout(ctx, budget)
}

// Revoke may run while RPC is in flight. Epoch cancellation and revision checks
// prevent late publication. Tombstones survive restart and reject orphan replay.
func (r *CatalogRuntime) Revoke(ctx context.Context, hashes []string, f CatalogFence) error {
	if ctx.Err() != nil {
		return ctx.Err()
	}
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.closed {
		return ingest.ErrClosed
	}
	if !catalogFenceFollows(f, r.disk.Fence) {
		return ingest.ErrFactoryStale
	}
	for _, h := range hashes {
		if !runtimeDigest(h) {
			return ingest.ErrFactoryEvent
		}
	}
	r.revision++
	r.disk.Revision = r.revision
	r.disk.Fence = f
	r.active = false
	if r.cancel != nil {
		r.cancel()
	}
	r.disk.Online = nil
	r.disk.History = nil
	r.emptySnapshotsLocked()
	if err := r.flushRevokedPinsLocked(); err != nil {
		return err
	}
	for _, h := range hashes {
		if !r.revokedLocked(h) {
			if len(r.disk.Revoked) >= r.options.Config.MaxCandidates {
				return errors.Join(ingest.ErrBudget, r.persistRebuildBarrierLocked())
			}
			r.disk.Revoked = append(r.disk.Revoked, strings.ToLower(h))
		}
	}
	blocks := make([]catalogSavedBlock, 0, len(r.disk.Blocks))
	var removed []catalogSavedBlock
	for _, b := range r.disk.Blocks {
		if !r.revokedLocked(b.Block.Anchor.Hash) {
			blocks = append(blocks, b)
		} else {
			removed = append(removed, b)
		}
	}
	r.disk.Blocks = blocks
	if err := r.saveRevokedPinsLocked(removed); err != nil {
		r.disk.Blocks = append(blocks, removed...)
		return errors.Join(err, r.persistRebuildBarrierLocked())
	}
	return r.flushRevokedPinsLocked()
}

// A compact durable barrier prevents restart from forgetting an overflowed
// revocation. Recovery requires rebuilding the hint directory from public data.
func (r *CatalogRuntime) persistRebuildBarrierLocked() error {
	r.blocked = true
	r.disk.RebuildRequired = true
	removed := r.disk.Blocks
	r.disk.Blocks = nil
	r.disk.Online = nil
	r.disk.History = nil
	r.disk.Revoked = nil
	if err := r.saveRevokedPinsLocked(removed); err != nil {
		return err
	}
	return r.flushRevokedPinsLocked()
}

func (r *CatalogRuntime) saveRevokedPinsLocked(removed []catalogSavedBlock) error {
	if len(removed) == 0 {
		return r.saveLocked()
	}
	releases := make([]runtimeRawRelease, 0, len(removed))
	for _, saved := range removed {
		releases = append(releases, runtimeRawRelease{
			Raw: saved.Block.Raw,
			Pin: r.pinReference(saved.Namespace, saved.Block.Anchor.Hash),
		})
	}
	pending, err := json.Marshal(releases)
	if err != nil {
		return err
	}
	raw, err := r.encodeLocked()
	if err != nil {
		return err
	}
	batch := r.db.NewBatch()
	defer batch.Close()
	if err := batch.Set(catalogKey, raw, nil); err != nil {
		return err
	}
	if err := batch.Set(catalogReleaseKey, pending, nil); err != nil {
		return err
	}
	return batch.Commit(pebble.Sync)
}

func (r *CatalogRuntime) flushRevokedPinsLocked() error {
	raw, closer, err := r.db.Get(catalogReleaseKey)
	if errors.Is(err, pebble.ErrNotFound) {
		return nil
	}
	if err != nil {
		return err
	}
	if int64(len(raw)) > r.options.Config.MaxBytes {
		_ = closer.Close()
		return ingest.ErrCorrupt
	}
	var releases []runtimeRawRelease
	err = json.Unmarshal(raw, &releases)
	_ = closer.Close()
	if err != nil || len(releases) > r.options.Config.MaxCandidates {
		return ingest.ErrCorrupt
	}
	for _, release := range releases {
		if release.Raw.Owner.Chain != r.options.Chain.Key ||
			(release.Pin != r.pinReference(ingest.CatalogOnline, release.Raw.Owner.Hash) &&
				release.Pin != r.pinReference(ingest.CatalogHistory, release.Raw.Owner.Hash)) {
			return ingest.ErrCorrupt
		}
		if err := r.options.Archive.ReleaseRaw(release.Raw, release.Pin); err != nil {
			return err
		}
	}
	return r.db.Delete(catalogReleaseKey, pebble.Sync)
}
func (r *CatalogRuntime) CatalogSnapshot(ns ingest.CatalogNamespace) RuntimeCatalogSnapshot {
	r.mu.Lock()
	defer r.mu.Unlock()
	s := r.online
	if ns == ingest.CatalogHistory {
		s = r.history
	} else if ns != ingest.CatalogOnline {
		return RuntimeCatalogSnapshot{}
	}
	if s.Ready && r.options.Providers.Gate(s.Anchor) != nil {
		s.Ready = false
		s.Entries = nil
		s.LastError = ErrProviderGate.Error()
	}
	if !r.active || r.blocked || r.closed {
		s.Ready = false
		s.Entries = nil
		if r.blocked {
			s.LastError = ErrCatalogRebuildRequired.Error()
		}
	}
	raw, _ := json.Marshal(s)
	var detached RuntimeCatalogSnapshot
	_ = json.Unmarshal(raw, &detached)
	return detached
}
func (r *CatalogRuntime) Close() error {
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.closed {
		return nil
	}
	r.closed = true
	r.active = false
	r.revision++
	if r.cancel != nil {
		r.cancel()
	}
	if r.options.HistoryClient != nil {
		r.options.HistoryClient.HTTP.CloseIdleConnections()
	}
	return r.db.Close()
}

func (r *CatalogRuntime) factoryOptions(client *rpc.Client) ingest.FactoryOptions {
	cfg := r.options.Config
	sources := make([]ingest.FactorySource, 0, len(cfg.Sources))
	for _, s := range cfg.Sources {
		sources = append(sources, ingest.FactorySource{Chain: r.options.Chain.Key, Address: s.Address, Version: s.Version, ProvenanceID: s.ProvenanceID, Since: s.Since, Until: s.Until})
	}
	return ingest.FactoryOptions{FilterSources: true, Sources: sources, Archive: r.options.Archive, Limits: ingest.FactoryLimits{Timeout: time.Duration(cfg.TimeoutMS) * time.Millisecond, MaxReceipts: cfg.MaxReceipts, MaxLogs: cfg.MaxLogs, MaxBytes: cfg.MaxBytes, MaxCandidates: cfg.MaxCandidates, MaxPools: cfg.MaxPools}, VerifyBlock: func(ctx context.Context, b ingest.FactoryBlock) error {
		if r.options.VerifyBlock != nil {
			return r.options.VerifyBlock(ctx, b)
		}
		return r.verifyHTTPBlock(ctx, client, b)
	},
		VerifySource: func(ctx context.Context, s ingest.FactorySource, b ingest.FactoryBlock) error {
			if historicalFactoryRaw(b.Raw) {
				if s.Version != historicalFactoryVersion {
					return nil // This deployment is filtered before admission.
				}
				return r.verifyHistoricalFactoryCode(ctx, s.Address, b.Raw)
			}
			return r.verifyFactoryCode(ctx, client, s.Address, b.Anchor.Hash)
		},
		KeepCandidate: func(c ingest.FactoryCandidate) bool {
			if historicalFactoryRaw(c.Raw) && c.Version != historicalFactoryVersion {
				return false
			}
			source, err := r.deployment(c.Factory)
			return err == nil && source.AllowsTokens(c.Token0, c.Token1)
		},
	}
}

func (r *CatalogRuntime) makeDiscovery(client *rpc.Client, revision uint64, staged map[string]RuntimeCatalogEntry) (*ingest.FactoryDiscovery, error) {
	options := r.factoryOptions(client)
	options.VerifyCurrent = func(ctx context.Context, a ingest.CatalogAnchor) error {
		if err := r.check(ctx, revision); err != nil {
			return err
		}
		return r.verifyAnchor(ctx, client, a)
	}
	options.ReadCurrent = func(ctx context.Context, c ingest.FactoryCandidate, a ingest.CatalogAnchor) (ingest.PoolAdmission, error) {
		isHistorical := historicalFactoryRaw(c.Raw)
		readCtx := ctx
		if isHistorical {
			var cancel context.CancelFunc
			readCtx, cancel = historicalFactoryCurrentReadContext(ctx)
			defer cancel()
		}
		entry, err := r.readCurrent(readCtx, client, c, a)
		if err != nil && isHistorical && ctx.Err() == nil {
			return ingest.PoolAdmission{}, ingest.ErrFactoryCandidateDeferred
		}
		if err == nil {
			staged[c.ID] = entry
		}
		return entry.Admission, err
	}
	options.Publish = func(ctx context.Context, b ingest.CatalogBatch) error { return r.publish(ctx, b, revision, staged) }
	return ingest.NewFactoryDiscovery(options)
}
func (r *CatalogRuntime) publish(ctx context.Context, b ingest.CatalogBatch, revision uint64, staged map[string]RuntimeCatalogEntry) error {
	if err := r.check(ctx, revision); err != nil {
		return err
	}
	r.mu.Lock()
	defer r.mu.Unlock()
	if revision != r.revision || !r.active || ctx.Err() != nil {
		return ingest.ErrFactoryStale
	}
	entries := append([]RuntimeCatalogEntry(nil), r.disk.Online...)
	if b.Namespace == ingest.CatalogHistory {
		entries = append([]RuntimeCatalogEntry(nil), r.disk.History...)
	}
	for _, admission := range b.Entries {
		entry, ok := staged[admission.Candidate.ID]
		if !ok || entry.Admission != admission || admission.At != r.anchor || r.revokedLocked(admission.Candidate.BlockHash) {
			return ingest.ErrFactoryAdmission
		}
		replaced := false
		for i, e := range entries {
			if e.Config.ID == entry.Config.ID {
				entries[i] = entry
				replaced = true
				break
			}
		}
		if !replaced {
			entries = append(entries, entry)
		}
	}
	total := len(entries) + len(r.disk.History)
	if b.Namespace == ingest.CatalogHistory {
		total = len(entries) + len(r.disk.Online)
	}
	if total > r.options.Config.MaxPools {
		return ingest.ErrBudget
	}
	sort.Slice(entries, func(i, j int) bool { return entries[i].Config.ID < entries[j].Config.ID })
	oldOnline, oldHistory := r.disk.Online, r.disk.History
	if b.Namespace == ingest.CatalogOnline {
		r.disk.Online = entries
	} else if b.Namespace == ingest.CatalogHistory {
		r.disk.History = entries
	} else {
		return ingest.ErrFactoryAdmission
	}
	if err := r.saveLocked(); err != nil {
		r.disk.Online = oldOnline
		r.disk.History = oldHistory
		return err
	}
	snapshot := RuntimeCatalogSnapshot{Namespace: b.Namespace, Fence: r.disk.Fence, Anchor: b.Anchor, Revision: revision, Ready: true, Coverage: "bounded-verified-creation-events", Entries: entries}
	if b.Namespace == ingest.CatalogOnline {
		r.online = snapshot
	} else {
		r.history = snapshot
	}
	return nil
}

func (r *CatalogRuntime) deployment(address string) (config.FactoryDeployment, error) {
	for _, s := range r.options.Config.Sources {
		if s.Address == address {
			return s, nil
		}
	}
	return config.FactoryDeployment{}, ingest.ErrFactorySource
}
func (r *CatalogRuntime) verifyFactoryCode(ctx context.Context, c *rpc.Client, address, hash string) error {
	s, err := r.deployment(address)
	if err != nil {
		return err
	}
	var code string
	if err = c.Call(ctx, "eth_getCode", []any{address, map[string]any{"blockHash": hash, "requireCanonical": true}}, &code); err != nil {
		return err
	}
	return catalogCheckCode(code, s.FactoryCodeSHA256)
}
func catalogCheckCode(code, digest string) error {
	actual, err := catalogCodeDigest(code)
	if err != nil || actual != digest {
		return ingest.ErrFactorySource
	}
	return nil
}

func catalogCodeDigest(code string) (string, error) {
	if !strings.HasPrefix(code, "0x") || len(code) > 2+2*24576 {
		return "", ingest.ErrFactorySource
	}
	raw, err := hex.DecodeString(code[2:])
	if err != nil || len(raw) == 0 {
		return "", ingest.ErrFactorySource
	}
	sum := sha256.Sum256(raw)
	return hex.EncodeToString(sum[:]), nil
}

// Each attempt checks the complete anchor against one qualified provider.
// Replay and admission then use only the selected provider.
func (r *CatalogRuntime) selectAnchorClient(ctx context.Context, anchor ingest.CatalogAnchor) (*rpc.Client, error) {
	clients := r.options.Providers.QualifiedClients(anchor)
	r.mu.Lock()
	failed := r.failedProvider
	r.mu.Unlock()
	if failed != "" {
		for i, client := range clients {
			if client.Providers()[0].ID == failed {
				copy(clients[i:], clients[i+1:])
				clients[len(clients)-1] = client
				break
			}
		}
	}
	deadline, _ := ctx.Deadline() // Catalog operations always supply a deadline.
	last := error(ErrProviderGate)
	for i, client := range clients {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		attemptCtx, cancel := context.WithTimeout(ctx, time.Until(deadline)/time.Duration(len(clients)-i))
		err := r.verifyAnchor(attemptCtx, client, anchor)
		cancel()
		if err == nil {
			return client, nil
		}
		if errors.Is(err, rpc.ErrRecordingFailed) {
			return nil, err
		}
		last = err
	}
	return nil, last
}

func (r *CatalogRuntime) noteProviderFailure(revision uint64, client *rpc.Client, err error) bool {
	if client == nil {
		return false
	}
	switch rpc.Classify(err) {
	case rpc.Transient, rpc.Unavailable, rpc.RateLimited, rpc.BudgetExceeded, rpc.AccessDenied:
		r.mu.Lock()
		defer r.mu.Unlock()
		if r.revision == revision && !r.closed {
			r.failedProvider = client.Providers()[0].ID
			return true
		}
	}
	return false
}

// verifyAnchor checks exact HTTP header identity and method-specific selector
// negative controls. Balance capability alone never authorizes these methods.
func (r *CatalogRuntime) verifyAnchor(ctx context.Context, c *rpc.Client, a ingest.CatalogAnchor) error {
	if err := r.options.Providers.Gate(a); err != nil {
		return err
	}
	var b struct{ Number, Hash, ParentHash string }
	if err := c.Call(ctx, "eth_getBlockByNumber", []any{fmt.Sprintf("0x%x", a.Height), false}, &b); err != nil {
		return err
	}
	if b.Number != fmt.Sprintf("0x%x", a.Height) || !rpc.SameEVMHash(b.Hash, a.Hash) || !runtimeDigest(b.ParentHash) {
		return ingest.ErrFactoryStale
	}
	return r.methodControls(ctx, c, a)
}

func (r *CatalogRuntime) pinReference(ns ingest.CatalogNamespace, hash string) string {
	sum := sha256.Sum256([]byte(r.options.Path))
	return fmt.Sprintf("catalog:v1:%x:%s:%s:%s", sum[:12], r.options.Chain.Key, ns, strings.ToLower(hash))
}
