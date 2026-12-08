package reducer

// History shares the owner's Pebble and transaction lock, but has no online
// publication capability. Coverage is qualified by dataset AND canonical revision.
import (
	"bytes"
	"context"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"github.com/cockroachdb/pebble"
	"math"
	"slices"
	"sort"
	"strings"
	"sync"
	"time"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
)

var (
	ErrHistoryCapacity               = errors.New("HISTORY_CAPACITY")
	ErrHistoryClaim                  = errors.New("HISTORY_CLAIM_REVOKED")
	ErrHistoryIdle                   = errors.New("HISTORY_IDLE")
	ErrHistoryRevision               = errors.New("HISTORY_CANONICAL_REVISION_CHANGED")
	ErrHistoryDataset                = errors.New("HISTORY_DATASET_SCOPE_CHANGED")
	ErrHistoryState                  = errors.New("HISTORY_QUEUE_STATE")
	ErrHistoryParentDiscontinuity    = errors.New("HISTORY_PARENT_DISCONTINUITY")
	ErrHistoryTimestampDiscontinuity = errors.New("HISTORY_TIMESTAMP_DISCONTINUITY")
	ErrHistoryBaselineAnchor         = errors.New("HISTORY_BASELINE_ANCHOR_MISMATCH")
)
var historyQueueKey = []byte("history/jobs/v1")

const HistoryBaselineFactsGap = "BASELINE_BLOCK_FACTS_NOT_COLLECTED"

const acceptanceFixedHistoryGap = "ACCEPTANCE_FIXED_HISTORY_GAP"

var historyPendingBaselineKey = []byte("history/pending-baseline")

const maxHistoryJobRecords = 4096
const maxHistoryMetadataBytes = 4 << 20
const maxHistoryProofBlocks = 512

type pendingHistoryBaseline struct {
	domain.SnapshotRef
	Gaps []domain.Gap `json:"pending_gaps,omitempty"`
}

func (s *Store) pendingHistoryBaseline() (pendingHistoryBaseline, error) {
	var ref pendingHistoryBaseline
	raw, closer, err := s.db.Get(historyPendingBaselineKey)
	if errors.Is(err, pebble.ErrNotFound) {
		return ref, nil
	}
	if err != nil {
		return ref, err
	}
	defer closer.Close()
	if err = json.Unmarshal(raw, &ref); err != nil {
		return pendingHistoryBaseline{}, err
	}
	for i, gap := range ref.Gaps {
		if gap.From > gap.To || gap.To >= ref.Block.Number || len(gap.Reason) > 256 ||
			(i > 0 && gap.From <= ref.Gaps[i-1].To) {
			return pendingHistoryBaseline{}, ErrHistoryState
		}
	}
	return ref, nil
}

func (s *Store) stageHistoryBaseline(batch *pebble.Batch, ref domain.SnapshotRef, gaps []domain.Gap) error {
	pending, err := s.pendingHistoryBaseline()
	if err != nil {
		return err
	}
	gaps = slices.Clone(gaps)
	// The marker declares a height, so a reorg retains the outstanding
	// range below the new head. The new queue binds it to the new branch.
	if pending.Block.ChainKey == ref.Block.ChainKey {
		if pending.Block.Number <= ref.Block.Number {
			ref = pending.SnapshotRef
		}
		gaps = append(gaps, pending.Gaps...)
	}
	// Only holes below the earliest baseline need explicit retention.
	// The pending baseline interval already covers every later height.
	sort.SliceStable(gaps, func(i, j int) bool { return gaps[i].From < gaps[j].From })
	retained := make([]domain.Gap, 0, len(gaps))
	for _, gap := range gaps {
		if gap.From >= ref.Block.Number {
			break
		}
		if gap.From > gap.To || len(gap.Reason) > 256 {
			return errors.New("HISTORY_GAP")
		}
		gap.To = min(gap.To, ref.Block.Number-1)
		if len(retained) > 0 && gap.From <= retained[len(retained)-1].To {
			last := &retained[len(retained)-1]
			if gap.To <= last.To {
				continue
			}
			gap.From = last.To + 1
		}
		if len(retained) > 0 {
			last := &retained[len(retained)-1]
			if last.To+1 == gap.From && last.Reason == gap.Reason {
				last.To = gap.To
				continue
			}
		}
		retained = append(retained, gap)
	}
	raw, err := json.Marshal(pendingHistoryBaseline{SnapshotRef: ref, Gaps: retained})
	if err != nil {
		return err
	}
	return batch.Set(historyPendingBaselineKey, raw, nil)
}

type HistoryQueueOptions struct {
	ExpectedOwner                    *domain.SnapshotRef
	Chain, DatasetID, DecoderVersion string
	MaxJobs, MaxBytes, MaxBlockBytes int
	ClaimTTL                         time.Duration
	// AcceptanceFixedHeight selects one disjoint job while retaining all normal
	// baseline declarations. Only the dedicated loopback harness sets it.
	AcceptanceFixedHeight uint64
}
type HistoryCandidate struct {
	PoolID   string `json:"pool_id"`
	Protocol string `json:"protocol"`
	Token0   string `json:"token0,omitempty"`
	Token1   string `json:"token1,omitempty"`
	Factory  string `json:"factory,omitempty"`
}
type HistoryJob struct {
	Reason                     string
	Baseline                   domain.BlockRef
	CanonicalEpoch             uint64
	From, To, Next             uint64
	Done                       bool
	Deferred                   bool `json:",omitempty"`
	FreshRead                  bool `json:",omitempty"`
	Attempts                   uint64
	RetryAt                    time.Time
	LastError, LastHash, Token string
	Until                      time.Time
}
type HistoryClaim struct {
	Height, From uint64
	Attempts     *uint64 `json:"Attempts,omitempty"`
	// PreviousError is the most recent retry code, omitted from receipts.
	PreviousError                                 string `json:"-"`
	Epoch, Token, DatasetID, Revision, OwnerScope string
}
type HistoryQueueStatus struct {
	Chain, Dataset, DatasetID, Revision, CurrentRevision, DecoderVersion, Authority, Canonicality string
	CanonicalEpoch                                                                                uint64
	ScopeStale, Declared, Complete                                                                bool
	Jobs                                                                                          []HistoryJob
	Covered, Gaps                                                                                 []domain.Gap
	LagBlocks                                                                                     uint64
	BacklogBlocks, UnqueuedBlocks                                                                 uint64
	PendingBaseline                                                                               *domain.Gap
	FactBlocks                                                                                    uint64
	Bytes                                                                                         int
	MaxJobs, MaxBytes                                                                             int
	ActiveJobs, RetainedJobLimit                                                                  int
	DeferredJobs                                                                                  int
	DeferredBlocks                                                                                uint64
	AcceptanceFixedHeight                                                                         uint64 `json:",omitempty"`
}
type historyQueueDisk struct {
	Version                                              int
	Chain, Owner, Epoch, DatasetID, Revision, OwnerScope string
	Assignment, CanonicalEpoch                           uint64
	OwnerGeneration                                      uint64 `json:",omitempty"`
	Jobs                                                 []HistoryJob
	FactBlocks                                           uint64
	Bytes                                                int    // all retained datasets/revisions, receipts and manifests
	ReplayBackfillAfter                                  string `json:",omitempty"`
	ReplayBackfillDone                                   bool   `json:",omitempty"`
}
type HistoryQueue struct {
	store   *Store
	options HistoryQueueOptions
	epoch   string
}
type HistoryRawPin struct {
	Raw       ingest.RawRef
	Reference string
}
type HistoryRawGroup struct {
	Parents     []string
	ID          string
	Pins        []HistoryRawPin
	ReplayInput string
	ProofBlocks []domain.BlockRef // Supporting headers bound by the raw replay input.
}

// HistoryRawReceipt is an immutable same-batch owner receipt. Ack is separate:
// a missing ack is recoverable; a missing receipt NEVER authorizes pin release.
type HistoryRawReceipt struct {
	Parents                                                          []string
	Version                                                          int
	Group, DatasetID, Revision, CommitID, FactsDigest, CatalogDigest string
	Claim                                                            HistoryClaim
	Block                                                            domain.BlockRef
	Pins                                                             []HistoryRawPin
}

func historyToken() (string, error) {
	var b [16]byte
	if _, e := rand.Read(b[:]); e != nil {
		return "", e
	}
	return hex.EncodeToString(b[:]), nil
}
func historyDigest(raw []byte) string { h, _ := domain.Hash(json.RawMessage(raw)); return h }
func validHistoryID(id string) bool {
	b, e := hex.DecodeString(id)
	return e == nil && len(b) == 32 && id == strings.ToLower(id)
}
func validHistoryToken(token string) bool {
	if len(token) != 32 || token != strings.ToLower(token) {
		return false
	}
	_, err := hex.DecodeString(token)
	return err == nil
}
func (q *HistoryQueue) revision() string {
	id, _ := domain.Hash(struct {
		Chain, Owner               string
		Assignment, CanonicalEpoch uint64
	}{q.options.Chain, q.store.owner, q.store.assignment, q.store.durable.CanonicalEpoch})
	return id
}
func (s *Store) OpenHistoryQueue(o HistoryQueueOptions) (*HistoryQueue, error) {
	if domain.ValidateChain(o.Chain) != nil {
		return nil, errors.New("HISTORY_CHAIN")
	}
	if !validHistoryID(o.DatasetID) {
		return nil, ErrHistoryDataset
	}
	if o.MaxJobs == 0 {
		o.MaxJobs = 128
	}
	if o.MaxBytes == 0 {
		o.MaxBytes = 64 << 20
	}
	if o.MaxBlockBytes == 0 {
		o.MaxBlockBytes = 4 << 20
	}
	if o.ClaimTTL == 0 {
		o.ClaimTTL = 30 * time.Second
	}
	if o.MaxJobs < 1 || o.MaxJobs > maxHistoryJobRecords || o.MaxBytes < 1 || o.MaxBlockBytes < 1 || o.MaxBlockBytes > 64<<20 || o.ClaimTTL <= 0 {
		return nil, errors.New("HISTORY_LIMITS")
	}
	epoch, e := historyToken()
	if e != nil {
		return nil, e
	}
	q := &HistoryQueue{store: s, options: o, epoch: epoch}
	s.mu.Lock()
	defer s.mu.Unlock()
	if o.ExpectedOwner != nil && s.durable != *o.ExpectedOwner {
		return nil, ErrHistoryDataset
	}
	d, e := q.load(false)
	if e != nil {
		return nil, e
	}
	batch := s.db.NewBatch()
	defer batch.Close()
	if e = q.bind(&d, o.DatasetID, batch); e != nil {
		return nil, e
	}
	d.Epoch = epoch
	d.Assignment = s.assignment
	for i := range d.Jobs {
		d.Jobs[i].Token = ""
		d.Jobs[i].Until = time.Time{}
	}
	q.limitHistoryJobs(&d)
	// Reconstruct declarations, including baseline H itself, after crash-before-hook.
	if saved := s.durable; saved.Block.ChainKey != "" {
		if saved.Block.ChainKey != o.Chain || saved.OwnerService != s.owner || saved.OwnerAssignmentVersion > s.assignment {
			return nil, errors.New("HISTORY_BASELINE_OWNER")
		}
		compactCompletedHistoryJobs(&d)
		e = q.registerBaseline(context.Background(), &d, saved, s.durableGaps, batch)
		if e != nil {
			if !errors.Is(e, ErrHistoryCapacity) {
				return nil, e
			}
			// Keep the queue inspectable and runnable. Older owners may
			// have committed this baseline before durable markers existed.
			if e = s.stageHistoryBaseline(batch, saved, s.durableGaps); e != nil {
				return nil, e
			}
		}
	}
	if e = q.save(context.Background(), d, batch); e != nil {
		return nil, e
	}
	return q, nil
}
func (q *HistoryQueue) load(fence bool) (historyQueueDisk, error) {
	d := historyQueueDisk{Version: 2, Chain: q.options.Chain, Owner: q.store.owner, Assignment: q.store.assignment}
	if q.store.closed || q.store.failed {
		return d, ErrOwnerReopenRequired
	}
	b, c, e := q.store.db.Get(historyQueueKey)
	if errors.Is(e, pebble.ErrNotFound) {
		if fence {
			return d, ErrHistoryClaim
		}
		return d, nil
	}
	if e != nil {
		return d, e
	}
	defer c.Close()
	if len(b) > maxHistoryMetadataBytes || json.Unmarshal(b, &d) != nil || (d.Version != 1 && d.Version != 2) || d.Chain != q.options.Chain || d.Owner != q.store.owner || d.Assignment > q.store.assignment || d.Bytes < 0 {
		return d, errors.New("HISTORY_QUEUE_IDENTITY")
	}
	if e := validateHistoryDisk(d); e != nil {
		return d, e
	}
	if uint64(d.Bytes) > uint64(q.options.MaxBytes) {
		return d, ErrHistoryCapacity
	}
	if fence && (d.Epoch != q.epoch || d.Assignment != q.store.assignment) {
		return d, ErrHistoryClaim
	}
	return d, nil
}

func validateHistoryDisk(d historyQueueDisk) error {
	if len(d.Jobs) > maxHistoryJobRecords {
		return ErrHistoryState
	}
	if d.ReplayBackfillAfter != "" && (d.ReplayBackfillDone || !validHistoryID(d.ReplayBackfillAfter)) {
		return ErrHistoryState
	}
	if d.Version == 2 && (!validHistoryID(d.DatasetID) || !validHistoryID(d.Revision)) {
		return ErrHistoryState
	}
	var previousTo uint64
	var havePrevious bool
	var completed uint64
	for _, job := range d.Jobs {
		if job.From > job.To || job.To == math.MaxUint64 || (havePrevious && job.From <= previousTo) || job.Next < job.From || job.Next > job.To+1 {
			return ErrHistoryState
		}
		if job.Done != (job.Next > job.To) {
			return ErrHistoryState
		}
		if job.Deferred && (job.Done || job.Token != "") {
			return ErrHistoryState
		}
		if job.Baseline.ChainKey != "" && job.Baseline.ChainKey != d.Chain {
			return ErrHistoryState
		}
		if job.Token != "" {
			if !validHistoryToken(job.Token) || job.Until.IsZero() || job.Done {
				return ErrHistoryState
			}
		} else if !job.Until.IsZero() {
			return ErrHistoryState
		}
		increment := job.Next - job.From
		if math.MaxUint64-completed < increment {
			return ErrHistoryState
		}
		completed += increment
		previousTo = job.To
		havePrevious = true
	}
	if completed != d.FactBlocks {
		return ErrHistoryState
	}
	return nil
}

// bind runs under Store.mu, in the same batch as enqueue/claim or an explicit
// dataset update. Old bytes remain attributed to their immutable qualified keys.
func (q *HistoryQueue) bind(d *historyQueueDisk, dataset string, b *pebble.Batch) error {
	revision := q.revision()
	changed := d.Version != 2 || d.DatasetID != dataset || d.Revision != revision
	if changed {
		if d.FactBlocks > 0 {
			oldDataset, oldRevision := d.DatasetID, d.Revision
			if oldDataset == "" {
				oldDataset = "legacy-unscoped-v1"
			}
			if oldRevision == "" {
				oldRevision = "legacy-height-only"
			}
			key := []byte("history/manifests/" + oldDataset + "/" + oldRevision)
			priorSize := 0
			var prior historyQueueDisk
			if raw, closer, err := q.store.db.Get(key); err == nil {
				priorSize = len(raw)
				valid := priorSize <= maxHistoryMetadataBytes && json.Unmarshal(raw, &prior) == nil
				closer.Close()
				if !valid || prior.Version != d.Version || prior.DatasetID != d.DatasetID ||
					prior.Revision != d.Revision || prior.Chain != d.Chain || prior.Owner != d.Owner ||
					prior.Assignment > q.store.assignment {
					return ErrHistoryState
				}
				if err = validateHistoryDisk(prior); err != nil {
					return err
				}
			} else if !errors.Is(err, pebble.ErrNotFound) {
				return err
			}
			if priorSize > d.Bytes {
				return ErrHistoryState
			}
			old, e := archiveHistoryCoverage(*d, prior.Jobs)
			if e != nil {
				return e
			}
			additional := len(old) - priorSize
			if additional > q.options.MaxBytes-d.Bytes {
				return ErrHistoryCapacity
			}
			if e = b.Set(key, old, nil); e != nil {
				return e
			}
			d.Bytes += additional
		}
		jobs := d.Jobs[:0]
		for _, j := range d.Jobs {
			j.Next = j.From
			j.Done = false
			j.Deferred = false
			j.FreshRead = false
			j.Attempts = 0
			j.RetryAt = time.Time{}
			j.LastError = ""
			j.LastHash = ""
			j.Token = ""
			j.Until = time.Time{}
			j.Baseline = q.store.durable.Block
			j.CanonicalEpoch = q.store.durable.CanonicalEpoch
			// All ranges now have the same anchor and no retained progress.
			// Adjacent declarations with the same reason can share a slot.
			if len(jobs) > 0 {
				previous := &jobs[len(jobs)-1]
				if previous.To+1 == j.From && previous.Reason == j.Reason {
					previous.To = j.To
					continue
				}
			}
			jobs = append(jobs, j)
		}
		d.Jobs = jobs
		d.FactBlocks = 0
		if e := q.restoreHistoryCoverage(d, dataset, revision, nil); e != nil {
			return e
		}
		q.limitHistoryJobs(d)
	}
	if changed || d.OwnerScope != q.store.durable.ScopeHash || d.OwnerGeneration != q.store.durable.OnlineGeneration {
		for i := range d.Jobs {
			d.Jobs[i].Token = ""
			d.Jobs[i].Until = time.Time{}
		}
	}
	d.Version = 2
	d.DatasetID = dataset
	d.Revision = revision
	d.OwnerScope = q.store.durable.ScopeHash
	d.OwnerGeneration = q.store.durable.OnlineGeneration
	d.CanonicalEpoch = q.store.durable.CanonicalEpoch
	return nil
}

func archiveHistoryCoverage(d historyQueueDisk, prior []HistoryJob) ([]byte, error) {
	ranges := make([]HistoryJob, 0, len(d.Jobs)+len(prior))
	for _, jobs := range [][]HistoryJob{d.Jobs, prior} {
		for _, job := range jobs {
			if job.Next > job.From {
				ranges = append(ranges, HistoryJob{
					From: job.From, To: job.Next - 1, Next: job.Next, Done: true, LastHash: job.LastHash,
				})
			}
		}
	}
	sort.Slice(ranges, func(i, j int) bool { return ranges[i].From < ranges[j].From })
	d.Jobs = make([]HistoryJob, 0, len(ranges))
	d.FactBlocks = 0
	for _, covered := range ranges {
		if len(d.Jobs) > 0 {
			last := &d.Jobs[len(d.Jobs)-1]
			if covered.From <= last.Next {
				switch {
				case covered.Next > last.Next:
					d.FactBlocks += covered.Next - last.Next
					last.To, last.Next, last.LastHash = covered.To, covered.Next, covered.LastHash
				case covered.Next == last.Next:
					if last.LastHash == "" {
						last.LastHash = covered.LastHash
					} else if covered.LastHash != "" && covered.LastHash != last.LastHash {
						return nil, ErrHistoryState
					}
				}
				continue
			}
		}
		d.Jobs = append(d.Jobs, covered)
		d.FactBlocks += covered.Next - covered.From
	}
	if len(d.Jobs) > maxHistoryJobRecords {
		return nil, ErrHistoryCapacity
	}
	raw, err := json.Marshal(d)
	if len(raw) > maxHistoryMetadataBytes {
		return nil, ErrHistoryCapacity
	}
	return raw, err
}

// Restore only the contiguous prefix of each requested interval, and only
// from a manifest of the exact dataset and canonical revision.
func (q *HistoryQueue) restoreHistoryCoverage(d *historyQueueDisk, dataset, revision string, verifiedJob *HistoryJob) error {
	var saved historyQueueDisk
	raw, closer, err := q.store.db.Get([]byte("history/manifests/" + dataset + "/" + revision))
	if errors.Is(err, pebble.ErrNotFound) {
		return nil
	}
	if err != nil {
		return err
	}
	valid := len(raw) <= maxHistoryMetadataBytes && json.Unmarshal(raw, &saved) == nil
	closer.Close()
	if !valid || saved.Version != 2 || saved.DatasetID != dataset || saved.Revision != revision || saved.Chain != d.Chain ||
		saved.Owner != d.Owner || saved.Assignment > q.store.assignment {
		return ErrHistoryState
	}
	if err = validateHistoryDisk(saved); err != nil {
		return err
	}
	for i := range d.Jobs {
		job := &d.Jobs[i]
		if (verifiedJob != nil && job != verifiedJob) || job.Done || job.Token != "" {
			continue
		}
		start := job.Next
		first := sort.Search(len(saved.Jobs), func(i int) bool {
			return saved.Jobs[i].To >= start
		})
		for _, archived := range saved.Jobs[first:] {
			if archived.From > job.Next || archived.Next <= job.Next {
				break
			}
			job.Next = min(job.To+1, archived.Next)
			if job.Next == archived.Next {
				job.LastHash = archived.LastHash
			} else {
				job.LastHash = ""
			}
			if job.Next > job.To {
				break
			}
		}
		if job.Next == start {
			continue
		}
		var fact historyBlockHeader
		if err = q.readLocked(historyFactKey(dataset, revision, job.Next-1), &fact); err != nil {
			return err
		}
		if len(fact.Blocks) != 1 {
			return ErrHistoryState
		}
		last := fact.Blocks[0].Block
		if last.ChainKey != d.Chain || last.Number != job.Next-1 ||
			(job.LastHash != "" && last.Hash != job.LastHash) {
			return ErrHistoryState
		}
		head := q.store.durable.Block
		if err = checkHistoryAnchor(last, head); err != nil {
			return err
		}
		if head.ChainKey == d.Chain && start <= head.Number && head.Number < last.Number {
			var boundary historyBlockHeader
			if err = q.readLocked(historyFactKey(dataset, revision, head.Number), &boundary); err != nil {
				return err
			}
			if len(boundary.Blocks) != 1 || boundary.Blocks[0].Block != head {
				return ErrHistoryBaselineAnchor
			}
		}
		job.LastHash = last.Hash
		job.Done = job.Next > job.To
		job.FreshRead = false
		if job.LastError == HistoryArchiveReprojectionRetry {
			job.LastError = ""
		}
		d.FactBlocks += job.Next - start
	}
	compactCompletedHistoryJobs(d)
	return nil
}

// BindDataset CASes against the exact owner reference supplied with a frozen
// pool/factory scope. It does no network work and revokes in-flight old claims.
func (q *HistoryQueue) BindDataset(ctx context.Context, id, decoderVersion string, expected domain.SnapshotRef) error {
	if !validHistoryID(id) {
		return ErrHistoryDataset
	}
	q.store.mu.Lock()
	defer q.store.mu.Unlock()
	if q.store.reorg != nil {
		return ErrHistoryRevision
	}
	d, e := q.load(true)
	if e != nil {
		return e
	}
	if q.store.durable != expected {
		return ErrHistoryDataset
	}
	if d.DatasetID == id && q.options.DecoderVersion != "" && q.options.DecoderVersion != decoderVersion {
		return ErrHistoryDataset
	}
	if d.DatasetID == id && d.Revision == q.revision() && d.OwnerScope == expected.ScopeHash &&
		d.OwnerGeneration == expected.OnlineGeneration {
		if err := ctx.Err(); err != nil {
			return err
		}
		q.options.DecoderVersion = decoderVersion
		return nil
	}
	b := q.store.db.NewBatch()
	defer b.Close()
	if e = q.bind(&d, id, b); e != nil {
		return e
	}
	if e = q.save(ctx, d, b); e != nil {
		return e
	}
	q.options.DatasetID = id
	q.options.DecoderVersion = decoderVersion
	return nil
}
func (q *HistoryQueue) save(ctx context.Context, d historyQueueDisk, b *pebble.Batch) error {
	if e := ctx.Err(); e != nil {
		return e
	}
	if e := validateHistoryDisk(d); e != nil {
		return e
	}
	if d.Bytes < 0 {
		return ErrHistoryState
	}
	if d.Bytes > q.options.MaxBytes {
		return ErrHistoryCapacity
	}
	raw, e := json.Marshal(d)
	if e != nil {
		return e
	}
	if len(raw) > maxHistoryMetadataBytes {
		return ErrHistoryCapacity
	}
	if b == nil {
		b = q.store.db.NewBatch()
		defer b.Close()
	}
	if e = b.Set(historyQueueKey, raw, nil); e != nil {
		return e
	}
	if e = ctx.Err(); e != nil {
		return e
	}
	// Only actual I/O reaches this primitive. Validation/budget failures above do
	// not poison owner state; an uncertain history write fences the entire owner.
	return q.store.commitOwnerBatch(b)
}
func (q *HistoryQueue) registerBaseline(ctx context.Context, d *historyQueueDisk, r domain.SnapshotRef, gaps []domain.Gap, batch *pebble.Batch) error {
	pending, err := q.store.pendingHistoryBaseline()
	if err != nil {
		return err
	}
	from := r.Block.Number
	if pending.Block.ChainKey != "" {
		if pending.Block.ChainKey != r.Block.ChainKey || pending.Block.Number > r.Block.Number {
			return ErrHistoryRevision
		}
		from = pending.Block.Number
	}
	for _, g := range gaps {
		if g.To >= r.Block.Number {
			return errors.New("HISTORY_BASELINE_RANGE")
		}
	}
	declarations := append(slices.Clone(pending.Gaps), gaps...)
	if height := q.options.AcceptanceFixedHeight; height != 0 {
		if err := q.registerAcceptanceFixedGap(ctx, d, r, declarations, height); err != nil {
			return err
		}
	}
	declarations = append(declarations, domain.Gap{
		From: from, To: r.Block.Number, Reason: HistoryBaselineFactsGap,
	})
	// Scheduling from low to high lets adjacent ranges extend their
	// predecessor even when the input declaration order differs.
	sort.SliceStable(declarations, func(i, j int) bool {
		return declarations[i].From < declarations[j].From
	})
	// Keep the scheduled prefix of each declaration. The pending baseline
	// retains unscheduled intervals for a later claim after slots free up.
	blocked := false
	for i := range declarations {
		switch e := q.addGaps(ctx, d, declarations[i:i+1], &r); {
		case errors.Is(e, ErrHistoryCapacity):
			blocked = true
		case e != nil:
			return e
		}
	}
	if blocked {
		return ErrHistoryCapacity
	}
	if pending.Block.ChainKey == "" {
		return nil
	}
	return batch.Delete(historyPendingBaselineKey, nil)
}

func (q *HistoryQueue) registerAcceptanceFixedGap(ctx context.Context, d *historyQueueDisk, baseline domain.SnapshotRef, gaps []domain.Gap, height uint64) error {
	if height >= baseline.Block.Number {
		return errors.New("ACCEPTANCE_HISTORY_HEIGHT_NOT_BEFORE_OWNER")
	}
	i := sort.Search(len(d.Jobs), func(i int) bool { return d.Jobs[i].To >= height })
	if i < len(d.Jobs) && d.Jobs[i].From <= height {
		j := d.Jobs[i]
		if j.From != height || j.To != height || j.Reason != acceptanceFixedHistoryGap {
			return errors.New("ACCEPTANCE_HISTORY_REQUIRES_FIXED_GAP_STATE")
		}
		return nil
	}
	for _, gap := range gaps {
		if gap.From <= height && height <= gap.To {
			return q.addGaps(ctx, d, []domain.Gap{{From: height, To: height, Reason: acceptanceFixedHistoryGap}}, &baseline)
		}
	}
	return errors.New("ACCEPTANCE_HISTORY_HEIGHT_NOT_DECLARED")
}

func (q *HistoryQueue) EnqueueBaseline(ctx context.Context, s domain.Snapshot) error {
	if s.Reference.OwnerService != q.store.owner || s.Reference.OwnerAssignmentVersion != q.store.assignment || s.Reference.Block.ChainKey != q.options.Chain {
		return errors.New("HISTORY_BASELINE_OWNER")
	}
	q.store.mu.Lock()
	defer q.store.mu.Unlock()
	d, e := q.load(true)
	if e != nil {
		return e
	}
	if q.store.reorg != nil || s.Reference != q.store.durable {
		return ErrHistoryRevision
	}
	if d.OwnerScope != s.Reference.ScopeHash {
		return ErrHistoryDataset
	}
	b := q.store.db.NewBatch()
	defer b.Close()
	if e = q.bind(&d, d.DatasetID, b); e != nil {
		return e
	}
	if e = q.registerBaseline(ctx, &d, s.Reference, s.HistoryGaps, b); e != nil {
		if errors.Is(e, ErrHistoryCapacity) {
			if markErr := q.store.stageHistoryBaseline(b, s.Reference, s.HistoryGaps); markErr != nil {
				return markErr
			}
			if saveErr := q.save(ctx, d, b); saveErr != nil {
				return saveErr
			}
		}
		return e
	}
	return q.save(ctx, d, b)
}
func (q *HistoryQueue) Enqueue(ctx context.Context, gaps []domain.Gap) error {
	if e := ctx.Err(); e != nil {
		return e
	}
	// Register in height order so a later declaration can extend the
	// preceding job before capacity is checked.
	gaps = slices.Clone(gaps)
	sort.SliceStable(gaps, func(i, j int) bool { return gaps[i].From < gaps[j].From })
	q.store.mu.Lock()
	defer q.store.mu.Unlock()
	if q.store.reorg != nil {
		return ErrHistoryRevision
	}
	d, e := q.load(true)
	if e != nil {
		return e
	}
	if d.OwnerScope != q.store.durable.ScopeHash {
		return ErrHistoryDataset
	}
	b := q.store.db.NewBatch()
	defer b.Close()
	if e = q.bind(&d, d.DatasetID, b); e != nil {
		return e
	}
	var anchor *domain.SnapshotRef
	if q.store.durable.Block.ChainKey == q.options.Chain {
		current := q.store.durable
		anchor = &current
	}
	if e = q.addGaps(ctx, &d, gaps, anchor); e != nil {
		return e
	}
	return q.save(ctx, d, b)
}
func (q *HistoryQueue) addGaps(ctx context.Context, d *historyQueueDisk, gaps []domain.Gap, baseline *domain.SnapshotRef) error {
	// Completed disjoint ranges retain coverage, but do not occupy an
	// active slot. Count new jobs after subtracting existing ranges rather
	// than charging for each declaration. The disk bounds total ranges.
	active := activeHistoryJobs(d.Jobs)
	for _, g := range gaps {
		if err := ctx.Err(); err != nil {
			return err
		}
		if g.From > g.To || g.To == math.MaxUint64 || len(g.Reason) > 256 {
			return errors.New("HISTORY_GAP")
		}
		// Scan sorted disjoint intervals once per declaration. Splitting a long gap
		// does not multiply nested pending-range scans or enumerate block heights.
		cursor := g.From
		covered := false
		capacityBlocked := false
		added := make([]HistoryJob, 0, 1)
		extensions := map[int]uint64{}
		prepends := map[int]uint64{}
		appendRange := func(from, to uint64) error {
			right := sort.Search(len(d.Jobs), func(i int) bool {
				return d.Jobs[i].From >= to+1
			})
			if right < len(d.Jobs) {
				job := d.Jobs[right]
				sameAnchor := baseline == nil ||
					(job.Baseline == baseline.Block && job.CanonicalEpoch == baseline.CanonicalEpoch)
				if job.From == to+1 && job.Next == job.From && job.Token == "" &&
					!job.FreshRead && job.Attempts == 0 && job.LastError == "" && job.RetryAt.IsZero() &&
					job.Reason == g.Reason && sameAnchor {
					prepends[right] = from
					return nil
				}
			}
			// Continue at the existing Next and retain the covered prefix.
			// An unfinished job must keep the anchor of its in-flight work.
			i := sort.Search(len(d.Jobs), func(i int) bool {
				return d.Jobs[i].To+1 >= from
			})
			if i < len(d.Jobs) && d.Jobs[i].To+1 == from {
				job := d.Jobs[i]
				sameAnchor := baseline == nil ||
					(job.Baseline == baseline.Block && job.CanonicalEpoch == baseline.CanonicalEpoch)
				fixedBoundary := q.options.AcceptanceFixedHeight != 0 &&
					(job.Reason == acceptanceFixedHistoryGap || g.Reason == acceptanceFixedHistoryGap)
				if !fixedBoundary && (job.Done || sameAnchor) {
					if job.Done {
						if active >= q.options.MaxJobs {
							return ErrHistoryCapacity
						}
						active++
					}
					extensions[i] = to
					return nil
				}
			}
			if active >= q.options.MaxJobs || len(d.Jobs)+len(added) >= maxHistoryJobRecords {
				return ErrHistoryCapacity
			}
			j := HistoryJob{From: from, To: to, Next: from, Reason: g.Reason}
			if baseline != nil {
				j.Baseline = baseline.Block
				j.CanonicalEpoch = baseline.CanonicalEpoch
			}
			added = append(added, j)
			active++
			return nil
		}
		first := sort.Search(len(d.Jobs), func(i int) bool { return d.Jobs[i].To >= cursor })
		for _, j := range d.Jobs[first:] {
			if err := ctx.Err(); err != nil {
				return err
			}
			if j.From > g.To {
				break
			}
			if j.From > cursor {
				if e := appendRange(cursor, j.From-1); e != nil {
					if !errors.Is(e, ErrHistoryCapacity) {
						return e
					}
					capacityBlocked = true
					break
				}
			}
			if j.To >= g.To {
				covered = true
				break
			}
			cursor = j.To + 1
		}
		if !covered && !capacityBlocked {
			if e := appendRange(cursor, g.To); e != nil {
				if !errors.Is(e, ErrHistoryCapacity) {
					return e
				}
				capacityBlocked = true
			}
		}
		for i, from := range prepends {
			d.Jobs[i].From = from
			d.Jobs[i].Next = from
		}
		for i, to := range extensions {
			job := &d.Jobs[i]
			job.To = to
			if job.Done {
				job.Done = false
				job.Reason = g.Reason
				job.Attempts = 0
				if baseline != nil {
					job.Baseline = baseline.Block
					job.CanonicalEpoch = baseline.CanonicalEpoch
				}
			}
		}
		d.Jobs = append(d.Jobs, added...)
		sort.Slice(d.Jobs, func(i, j int) bool { return d.Jobs[i].From < d.Jobs[j].From })
		if capacityBlocked {
			return ErrHistoryCapacity
		}
	}
	return nil
}

func activeHistoryJobs(jobs []HistoryJob) int {
	active := 0
	for _, job := range jobs {
		if !job.Done && !job.Deferred {
			active++
		}
	}
	return active
}

// A dataset or owner change can make many formerly complete ranges runnable.
// Retain their declarations and admit only as many jobs as the active limit.
func (q *HistoryQueue) limitHistoryJobs(d *historyQueueDisk) {
	available := q.options.MaxJobs
	head := q.store.durable.Block
	for i := range d.Jobs {
		job := &d.Jobs[i]
		if job.Done {
			continue
		}
		job.Deferred = available == 0 || (head.ChainKey != "" && job.Next > head.Number)
		if !job.Deferred {
			available--
		}
	}
}

func (q *HistoryQueue) refreshHistoryAdmission(d *historyQueueDisk) bool {
	head := q.store.durable.Block
	changed := false
	if head.ChainKey != "" {
		for i := range d.Jobs {
			job := &d.Jobs[i]
			if !job.Done && !job.Deferred && job.Next > head.Number {
				job.Deferred = true
				job.Token = ""
				job.Until = time.Time{}
				changed = true
			}
		}
	}
	available := q.options.MaxJobs - activeHistoryJobs(d.Jobs)
	for i := range d.Jobs {
		if available <= 0 {
			break
		}
		job := &d.Jobs[i]
		if !job.Deferred || (head.ChainKey != "" && job.Next > head.Number) {
			continue
		}
		job.Deferred = false
		available--
		changed = true
	}
	return changed
}

func compactCompletedHistoryJobs(d *historyQueueDisk) {
	jobs := d.Jobs[:0]
	for _, job := range d.Jobs {
		if len(jobs) > 0 {
			last := &jobs[len(jobs)-1]
			if last.Done && job.Done && last.To+1 == job.From {
				// Keep the end block metadata from the right-hand range.
				job.From = last.From
				*last = job
				continue
			}
		}
		jobs = append(jobs, job)
	}
	d.Jobs = jobs
}

func (q *HistoryQueue) Claim(ctx context.Context, now time.Time) (HistoryClaim, error) {
	if e := ctx.Err(); e != nil {
		return HistoryClaim{}, e
	}
	q.store.mu.Lock()
	defer q.store.mu.Unlock()
	d, e := q.load(true)
	if e != nil {
		return HistoryClaim{}, e
	}
	if q.store.reorg != nil {
		return HistoryClaim{}, ErrHistoryRevision
	}
	// A canonical revision can change at the same time as the pool scope.
	// Only BindDataset may adopt that new scope and its matching decoder.
	if d.OwnerScope != q.store.durable.ScopeHash {
		return HistoryClaim{}, ErrHistoryDataset
	}
	b := q.store.db.NewBatch()
	defer b.Close()
	switched := d.Revision != q.revision() || d.OwnerGeneration != q.store.durable.OnlineGeneration
	if switched {
		if e = q.bind(&d, d.DatasetID, b); e != nil {
			return HistoryClaim{}, e
		}
	}
	for _, j := range d.Jobs {
		if j.Token != "" && now.Before(j.Until) {
			return HistoryClaim{}, ErrHistoryIdle
		}
	}
	admissionChanged := q.refreshHistoryAdmission(&d)
	pending, e := q.store.pendingHistoryBaseline()
	if e != nil {
		return HistoryClaim{}, e
	}
	registered := false
	registrationBlocked := false
	if pending.Block.ChainKey != "" && (pending.Block.ChainKey != d.Chain ||
		pending.Block.Number <= q.store.durable.Block.Number) {
		ref := q.store.durable
		previousJobs := append([]HistoryJob(nil), d.Jobs...)
		e = q.registerBaseline(ctx, &d, ref, q.store.durableGaps, b)
		switch {
		case e == nil:
			registered = true
		case errors.Is(e, ErrHistoryCapacity):
			// Continue with any registered jobs while the marker retains the
			// remainder, including when the next runnable job is backed off.
			registered = !slices.Equal(previousJobs, d.Jobs)
			registrationBlocked = true
		default:
			return HistoryClaim{}, e
		}
	}
	selected := -1
	var attempts uint64
	var overdue time.Time
	retryPriorityBefore := now.Add(-q.options.ClaimTTL)
	for i, j := range d.Jobs {
		if j.Done || j.Deferred || now.Before(j.RetryAt) {
			continue
		}
		if height := q.options.AcceptanceFixedHeight; height != 0 && (j.From != height || j.To != height || j.Reason != acceptanceFixedHistoryGap) {
			continue
		}
		if q.store.durable.Block.ChainKey != "" && j.Next > q.store.durable.Block.Number {
			continue
		}
		jobAttempts := j.Attempts
		if j.LastError == "" && j.RetryAt.IsZero() {
			// Older queues retained the preceding block's retry count.
			jobAttempts = 0
		}
		// A retry that has waited a full claim window takes priority over
		// untried blocks. The persisted retry time makes this survive restart.
		if !j.RetryAt.IsZero() && !j.RetryAt.After(retryPriorityBefore) {
			if overdue.IsZero() || j.RetryAt.Before(overdue) {
				selected, attempts, overdue = i, jobAttempts, j.RetryAt
			}
			continue
		}
		if overdue.IsZero() && (selected < 0 || jobAttempts < attempts) {
			selected, attempts = i, jobAttempts
		}
	}
	if selected >= 0 {
		j := &d.Jobs[selected]
		token, e := historyToken()
		if e != nil {
			return HistoryClaim{}, e
		}
		j.Token = token
		j.Until = now.Add(q.options.ClaimTTL)
		j.Attempts = attempts
		c := HistoryClaim{Height: j.Next, From: j.From, Attempts: &attempts, PreviousError: j.LastError, Epoch: q.epoch, Token: token, DatasetID: d.DatasetID, Revision: d.Revision, OwnerScope: d.OwnerScope}
		return c, q.save(ctx, d, b)
	}
	if switched || admissionChanged || registered {
		if e = q.save(ctx, d, b); e != nil {
			return HistoryClaim{}, e
		}
	}
	if registrationBlocked {
		return HistoryClaim{}, ErrHistoryCapacity
	}
	return HistoryClaim{}, ErrHistoryIdle
}
func (q *HistoryQueue) claimed(d *historyQueueDisk, c HistoryClaim, live bool) (*HistoryJob, error) {
	if c.Epoch != q.epoch || c.Token == "" || c.DatasetID != d.DatasetID || c.Revision != d.Revision || c.OwnerScope != d.OwnerScope {
		return nil, ErrHistoryClaim
	}
	if q.store.reorg != nil || d.Revision != q.revision() || d.OwnerGeneration != q.store.durable.OnlineGeneration {
		return nil, ErrHistoryRevision
	}
	if d.OwnerScope != q.store.durable.ScopeHash {
		return nil, ErrHistoryDataset
	}
	for i := range d.Jobs {
		j := &d.Jobs[i]
		if j.From == c.From && j.Next == c.Height && j.Token == c.Token && !j.Done && (!live || time.Now().Before(j.Until)) {
			return j, nil
		}
	}
	return nil, ErrHistoryClaim
}
func historyFactKey(dataset, revision string, n uint64) []byte {
	return []byte(fmt.Sprintf("history/facts/%s/%s/%020d", dataset, revision, n))
}
func historyCandidateKey(dataset, revision string, n uint64) []byte {
	return []byte(fmt.Sprintf("history/catalog/%s/%s/%020d", dataset, revision, n))
}

const historyReceiptPrefix = "history/raw-receipts/"

func historyReceiptKey(group string) []byte { return []byte(historyReceiptPrefix + group) }

func historyReplayKey(height uint64) []byte {
	return []byte(fmt.Sprintf("history/replay-input/%020d", height))
}

type historyReplayInput struct{ Group, RawID string }

// A dataset and canonical revision own one value per key. Returning to a
// previously used dataset can replay its facts without charging their bytes
// again or allowing an old proof to start referring to different bytes.
func (q *HistoryQueue) stageHistoryValue(b *pebble.Batch, key, value []byte, conflict string) (bool, error) {
	old, closer, err := q.store.db.Get(key)
	if err == nil {
		same := bytes.Equal(old, value)
		closer.Close()
		if !same {
			return false, errors.New(conflict)
		}
		return false, nil
	}
	if !errors.Is(err, pebble.ErrNotFound) {
		return false, err
	}
	if err = b.Set(key, value, nil); err != nil {
		return false, err
	}
	return true, nil
}

func (q *HistoryQueue) Complete(ctx context.Context, c HistoryClaim, f domain.FactBatch, candidates []HistoryCandidate, groups ...HistoryRawGroup) error {
	if e := ctx.Err(); e != nil {
		return e
	}
	if len(f.Blocks) != 1 || f.Blocks[0].Block.ChainKey != q.options.Chain || f.Blocks[0].Block.Number != c.Height {
		return errors.New("HISTORY_FACT_POSITION")
	}
	if e := f.Validate("BLOCK_COMMIT", f.Blocks[0].Block); e != nil {
		return e
	}
	if len(candidates) > domain.MaxHistoryFactoryCandidates || len(groups) > 1 {
		return ErrHistoryCapacity
	}
	for _, v := range candidates {
		if v.PoolID == "" || v.Protocol == "" || len(v.PoolID)+len(v.Protocol)+len(v.Token0)+len(v.Token1)+len(v.Factory) > 1024 {
			return errors.New("HISTORY_CANDIDATE")
		}
	}
	facts, e := json.Marshal(f)
	if e != nil {
		return e
	}
	catalog, e := json.Marshal(candidates)
	if e != nil {
		return e
	}
	size := len(facts) + len(catalog)
	var proof HistoryRawReceipt
	var rawProof []byte
	var replayInput historyReplayInput
	var proofBlocks []domain.BlockRef
	if len(groups) > 0 {
		g := groups[0]
		if !validHistoryID(g.ID) || len(g.Pins) == 0 || len(g.Pins) > 512 || len(g.Parents) > 16 ||
			len(g.ProofBlocks) > maxHistoryProofBlocks {
			return errors.New("HISTORY_RAW_GROUP")
		}
		seen := map[string]bool{}
		for _, p := range g.Pins {
			if p.Raw.Owner.Chain != q.options.Chain || !validHistoryID(p.Raw.ID) || !validHistoryID(p.Raw.Digest) || p.Raw.Bytes < 0 || p.Reference == "" || len(p.Reference) > 512 || seen[p.Raw.ID+"/"+p.Reference] {
				return errors.New("HISTORY_RAW_PIN")
			}
			seen[p.Raw.ID+"/"+p.Reference] = true
			if p.Raw.ID == g.ReplayInput && p.Raw.Owner.Height == c.Height {
				replayInput = historyReplayInput{Group: g.ID, RawID: p.Raw.ID}
			}
		}
		if (g.ReplayInput != "" || len(g.ProofBlocks) > 0) && replayInput.RawID == "" {
			return errors.New("HISTORY_RAW_REPLAY_INPUT")
		}
		proofBlocks = g.ProofBlocks
		for _, parent := range g.Parents {
			if !validHistoryID(parent) || parent == g.ID {
				return errors.New("HISTORY_RAW_PARENT")
			}
		}
		proof = HistoryRawReceipt{Parents: g.Parents, Version: 1, Group: g.ID, DatasetID: c.DatasetID, Revision: c.Revision, Claim: c, Block: f.Blocks[0].Block, FactsDigest: historyDigest(facts), CatalogDigest: historyDigest(catalog), Pins: g.Pins}
		proof.CommitID, _ = domain.Hash(proof)
		rawProof, e = json.Marshal(proof)
		if e != nil {
			return e
		}
		size += len(rawProof) + 256
	}
	if size > q.options.MaxBlockBytes {
		return ErrHistoryCapacity
	}
	q.store.mu.Lock()
	defer q.store.mu.Unlock()
	d, e := q.load(true)
	if e != nil {
		return e
	}
	j, e := q.claimed(&d, c, true)
	if e != nil {
		return e
	}
	if q.options.DecoderVersion != "" && f.DecoderVersion != q.options.DecoderVersion {
		return ErrHistoryDataset
	}
	for _, parent := range proof.Parents {
		p, e := q.rawReceiptLocked(parent)
		if e != nil {
			return e
		}
		if p.Block.ChainKey != q.options.Chain {
			return errors.New("HISTORY_RAW_PARENT_CHAIN")
		}
	}
	block := f.Blocks[0].Block
	anchors, e := q.historyReadAnchors(d, j, block.Number)
	if e != nil {
		return e
	}
	if e = anchors.check(block); e != nil {
		return e
	}
	lookupProofNeighbor := q.historyProofLookup(d)
	for _, supporting := range proofBlocks {
		if e = ctx.Err(); e != nil {
			return e
		}
		if e = anchors.checkProofHeader(supporting); e != nil {
			return e
		}
		if supporting.Number != block.Number {
			if err := checkHistoryProofNeighbors(supporting, lookupProofNeighbor); err != nil {
				return err
			}
		}
	}
	b := q.store.db.NewBatch()
	defer b.Close()
	addedBytes := 0
	if added, e := q.stageHistoryValue(b, historyFactKey(d.DatasetID, d.Revision, c.Height), facts, "HISTORY_FACT_CONFLICT"); e != nil {
		return e
	} else if added {
		addedBytes += len(facts)
	}
	if added, e := q.stageHistoryValue(b, historyCandidateKey(d.DatasetID, d.Revision, c.Height), catalog, "HISTORY_CANDIDATE_CONFLICT"); e != nil {
		return e
	} else if added {
		addedBytes += len(catalog)
	}
	if len(rawProof) > 0 {
		if added, e := q.stageHistoryValue(b, historyReceiptKey(proof.Group), rawProof, "HISTORY_RAW_RECEIPT_CONFLICT"); e != nil {
			return e
		} else if added {
			addedBytes += len(rawProof) + 256
		}
	}
	if replayInput.RawID != "" {
		key := historyReplayKey(c.Height)
		value, err := json.Marshal(replayInput)
		if err != nil {
			return err
		}
		old, closer, err := q.store.db.Get(key)
		switch {
		case err == nil:
			oldBytes := len(old)
			closer.Close()
			if oldBytes != len(value) {
				return errors.New("HISTORY_RAW_REPLAY_INDEX")
			}
		case errors.Is(err, pebble.ErrNotFound):
			addedBytes += len(key) + len(value)
		default:
			return err
		}
		if err = b.Set(key, value, nil); err != nil {
			return err
		}
	}
	if addedBytes > q.options.MaxBytes-d.Bytes {
		return ErrHistoryCapacity
	}
	j.LastHash = block.Hash
	j.Token = ""
	j.Until = time.Time{}
	j.RetryAt = time.Time{}
	j.LastError = ""
	j.FreshRead = false
	j.Attempts = 0
	j.Done = j.Next == j.To
	j.Next++
	d.FactBlocks++
	d.Bytes += addedBytes
	if anchors.successor.ChainKey != "" && !j.Done {
		if e = q.restoreHistoryCoverage(&d, d.DatasetID, d.Revision, j); e != nil {
			return e
		}
	} else if j.Done {
		compactCompletedHistoryJobs(&d)
	}
	return q.save(ctx, d, b)
}

const (
	HistoryCanceledRetry            = "HISTORY_CANCELED_RETRY"
	HistoryArchiveReprojectionRetry = "HISTORY_ARCHIVE_REPROJECTION_RETRY"
)

func (j HistoryJob) requiresFreshRead() bool {
	// Older queues stored the first reprojection failure as the retry code.
	return j.FreshRead || j.LastError == HistoryArchiveReprojectionRetry
}

func (q *HistoryQueue) Retry(ctx context.Context, c HistoryClaim, at time.Time, code string) error {
	if e := ctx.Err(); e != nil {
		return e
	}
	if len(code) > 256 {
		return errors.New("HISTORY_RETRY_CODE")
	}
	q.store.mu.Lock()
	defer q.store.mu.Unlock()
	d, e := q.load(true)
	if e != nil {
		return e
	}
	j, e := q.claimed(&d, c, false)
	if e != nil {
		return e
	}
	if code != HistoryCanceledRetry && j.Attempts < math.MaxUint64 {
		j.Attempts++
	}
	j.RetryAt = at
	j.FreshRead = j.requiresFreshRead() || code == HistoryArchiveReprojectionRetry
	j.LastError = code
	j.Token = ""
	j.Until = time.Time{}
	return q.save(ctx, d, nil)
}
func (q *HistoryQueue) Status(ctx context.Context) (HistoryQueueStatus, error) {
	if e := ctx.Err(); e != nil {
		return HistoryQueueStatus{}, e
	}
	q.store.mu.RLock()
	defer q.store.mu.RUnlock()
	d, e := q.load(true)
	if e != nil {
		return HistoryQueueStatus{}, e
	}
	st := HistoryQueueStatus{Chain: d.Chain, Dataset: "configured swap pools and factory deployments", DatasetID: d.DatasetID, Revision: d.Revision, CurrentRevision: q.revision(), CanonicalEpoch: d.CanonicalEpoch, DecoderVersion: q.options.DecoderVersion, Authority: "public-block-complete-receipts-root-and-configured-witnesses", Canonicality: "RPC-observed; finality and independent consensus not established", Jobs: d.Jobs, FactBlocks: d.FactBlocks, Bytes: d.Bytes}
	st.ScopeStale = q.store.reorg != nil || d.Revision != st.CurrentRevision || d.OwnerScope != q.store.durable.ScopeHash
	st.MaxJobs = q.options.MaxJobs
	st.AcceptanceFixedHeight = q.options.AcceptanceFixedHeight
	st.MaxBytes = q.options.MaxBytes
	st.RetainedJobLimit = maxHistoryJobRecords
	for i, j := range d.Jobs {
		if st.ScopeStale {
			j.Next = j.From
			j.Done = false
			j.Deferred = true
		}
		if st.ScopeStale || d.OwnerGeneration != q.store.durable.OnlineGeneration {
			j.Token = ""
			j.Until = time.Time{}
			st.Jobs[i] = j
		}
		if j.Next > j.From {
			st.Covered = append(st.Covered, domain.Gap{From: j.From, To: j.Next - 1})
		}
		if !j.Done {
			if j.Deferred {
				st.DeferredJobs++
				st.DeferredBlocks = addHistoryRangeCount(st.DeferredBlocks, j.Next, j.To)
			} else {
				st.ActiveJobs++
			}
			reason := j.LastError
			if reason == "" {
				reason = j.Reason
			}
			st.Gaps = append(st.Gaps, domain.Gap{From: j.Next, To: j.To, Reason: reason})
			st.BacklogBlocks = addHistoryRangeCount(st.BacklogBlocks, j.Next, j.To)
			if head := q.store.durable.Block.Number; head > j.Next {
				st.LagBlocks = max(st.LagBlocks, head-j.Next)
			}
		}
	}
	if st.ScopeStale {
		st.FactBlocks = 0
	}
	pending, e := q.store.pendingHistoryBaseline()
	if e != nil {
		return HistoryQueueStatus{}, e
	}
	head := q.store.durable
	if pending.Block.ChainKey == d.Chain {
		st.PendingBaseline = &domain.Gap{From: pending.Block.Number, To: max(pending.Block.Number, head.Block.Number), Reason: HistoryBaselineFactsGap}
		addUnqueued := func(from, to uint64) {
			st.UnqueuedBlocks = addHistoryRangeCount(st.UnqueuedBlocks, from, to)
			st.BacklogBlocks = addHistoryRangeCount(st.BacklogBlocks, from, to)
			st.LagBlocks = max(st.LagBlocks, head.Block.Number-from)
		}
		// The pending marker also gates registration of the owner's declared
		// gaps. Count them once, even when they overlap the baseline interval.
		ranges := append(slices.Clone(pending.Gaps), q.store.durableGaps...)
		if pending.Block.Number <= head.Block.Number {
			ranges = append(ranges, *st.PendingBaseline)
		}
		sort.Slice(ranges, func(i, j int) bool { return ranges[i].From < ranges[j].From })
		var cursor uint64
		jobIndex := 0
		for _, gap := range ranges {
			cursor = max(cursor, gap.From)
			end := min(gap.To, head.Block.Number)
			for cursor <= end && jobIndex < len(d.Jobs) {
				job := d.Jobs[jobIndex]
				if job.From > end {
					break
				}
				if job.To < cursor {
					jobIndex++
					continue
				}
				if job.From > cursor {
					addUnqueued(cursor, job.From-1)
				}
				cursor = job.To + 1
				jobIndex++
			}
			if cursor <= end {
				addUnqueued(cursor, end)
				if end == math.MaxUint64 {
					break
				}
				cursor = end + 1
			}
		}
	}
	st.Declared = len(st.Jobs) > 0 || st.PendingBaseline != nil
	st.Complete = st.Declared && !st.ScopeStale && len(st.Gaps) == 0 && st.PendingBaseline == nil
	return st, nil
}

func addHistoryRangeCount(total, from, to uint64) uint64 {
	span := to - from
	if span >= math.MaxUint64-total {
		return math.MaxUint64
	}
	return total + span + 1
}
func (q *HistoryQueue) readLocked(key []byte, out any) error {
	b, c, e := q.store.db.Get(key)
	if e != nil {
		return e
	}
	defer c.Close()
	return json.Unmarshal(b, out)
}
func (q *HistoryQueue) Facts(ctx context.Context, n uint64) (domain.FactBatch, error) {
	view, err := q.CurrentFacts(ctx, n)
	return view.Facts, err
}

type HistoryFactView struct {
	DatasetID string
	Revision  string
	Facts     domain.FactBatch
}

// CurrentFacts reads the block and its revision under the same store lock.
func (q *HistoryQueue) CurrentFacts(ctx context.Context, n uint64) (HistoryFactView, error) {
	return q.currentFacts(ctx, n, "", "")
}

// CurrentFactsForRevision serves pinned pagination only while the requested
// dataset and revision are current. It never reads records from another scope.
func (q *HistoryQueue) CurrentFactsForRevision(ctx context.Context, n uint64, dataset, revision string) (HistoryFactView, error) {
	if !validHistoryID(dataset) || !validHistoryID(revision) {
		return HistoryFactView{}, ErrHistoryDataset
	}
	return q.currentFacts(ctx, n, dataset, revision)
}

func (q *HistoryQueue) currentFacts(ctx context.Context, n uint64, dataset, revision string) (HistoryFactView, error) {
	var view HistoryFactView
	if e := ctx.Err(); e != nil {
		return view, e
	}
	var raw []byte
	var decoder string
	var head domain.BlockRef
	e := func() error {
		q.store.mu.RLock()
		defer q.store.mu.RUnlock()
		d, err := q.load(true)
		if err != nil {
			return err
		}
		if q.store.reorg != nil || d.Revision != q.revision() || d.OwnerScope != q.store.durable.ScopeHash {
			return ErrHistoryRevision
		}
		view.DatasetID, view.Revision = d.DatasetID, d.Revision
		if dataset != "" && (dataset != d.DatasetID || revision != d.Revision) {
			return ErrHistoryRevision
		}
		head = q.store.durable.Block
		if head.ChainKey != "" && n > head.Number {
			return pebble.ErrNotFound
		}
		decoder = q.options.DecoderVersion
		raw, err = q.copyHistoryFactsLocked(d.DatasetID, d.Revision, n)
		return err
	}()
	if e != nil {
		return view, e
	}
	facts, e := q.decodeHistoryFacts(ctx, raw, n)
	if e != nil {
		return view, e
	}
	if decoder != "" && facts.DecoderVersion != decoder {
		return view, ErrHistoryDataset
	}
	if e = checkHistoryAnchor(facts.Blocks[0].Block, head); e != nil {
		return view, errors.Join(ErrHistoryRevision, e)
	}
	view.Facts = facts
	return view, nil
}
func (q *HistoryQueue) FactsAt(ctx context.Context, dataset, revision string, n uint64) (domain.FactBatch, error) {
	var f domain.FactBatch
	if !validHistoryID(dataset) || !validHistoryID(revision) {
		return f, ErrHistoryDataset
	}
	if e := ctx.Err(); e != nil {
		return f, e
	}
	q.store.mu.RLock()
	if _, e := q.load(true); e != nil {
		q.store.mu.RUnlock()
		return f, e
	}
	raw, e := q.copyHistoryFactsLocked(dataset, revision, n)
	q.store.mu.RUnlock()
	if e != nil {
		return f, e
	}
	return q.decodeHistoryFacts(ctx, raw, n)
}

func (q *HistoryQueue) copyHistoryFactsLocked(dataset, revision string, height uint64) ([]byte, error) {
	raw, closer, err := q.store.db.Get(historyFactKey(dataset, revision, height))
	if err != nil {
		return nil, err
	}
	defer closer.Close()
	return bytes.Clone(raw), nil
}

func (q *HistoryQueue) decodeHistoryFacts(ctx context.Context, raw []byte, height uint64) (domain.FactBatch, error) {
	var facts domain.FactBatch
	if err := ctx.Err(); err != nil {
		return facts, err
	}
	if err := json.Unmarshal(raw, &facts); err != nil {
		return domain.FactBatch{}, err
	}
	if len(facts.Blocks) != 1 || facts.Blocks[0].Block.Number != height ||
		facts.Blocks[0].Block.ChainKey != q.options.Chain {
		return domain.FactBatch{}, errors.New("HISTORY_FACT_POSITION")
	}
	if err := facts.Validate("BLOCK_COMMIT", facts.Blocks[0].Block); err != nil {
		return domain.FactBatch{}, err
	}
	if err := ctx.Err(); err != nil {
		return domain.FactBatch{}, err
	}
	return facts, nil
}
func (q *HistoryQueue) Candidates(ctx context.Context, n uint64) ([]HistoryCandidate, error) {
	var out []HistoryCandidate
	if e := ctx.Err(); e != nil {
		return nil, e
	}
	q.store.mu.RLock()
	defer q.store.mu.RUnlock()
	d, e := q.load(true)
	if e != nil {
		return nil, e
	}
	if q.store.reorg != nil || d.Revision != q.revision() || d.OwnerScope != q.store.durable.ScopeHash {
		return nil, ErrHistoryRevision
	}
	if head := q.store.durable.Block; head.ChainKey != "" {
		if n > head.Number {
			return nil, pebble.ErrNotFound
		}
		if head.Number-n <= 1 {
			var facts historyBlockHeader
			if e = q.readLocked(historyFactKey(d.DatasetID, d.Revision, n), &facts); e != nil {
				return nil, e
			}
			if len(facts.Blocks) != 1 || facts.Blocks[0].Block.Number != n {
				return nil, ErrHistoryState
			}
			if e = checkHistoryAnchor(facts.Blocks[0].Block, head); e != nil {
				return nil, errors.Join(ErrHistoryRevision, e)
			}
		}
	}
	e = q.readLocked(historyCandidateKey(d.DatasetID, d.Revision, n), &out)
	return out, e
}

type historyBlockHeader struct {
	Blocks []struct {
		Block domain.BlockRef `json:"block"`
	} `json:"blocks"`
}

type historyReadAnchors struct {
	chain, lastHash        string
	height                 uint64
	baseline, current      domain.BlockRef
	predecessor, successor domain.BlockRef
}

// ClaimBlockCheck freezes the target and its adjacent boundaries. While the
// proof is read, compare farther headers with facts from the same revision.
// Complete rechecks the selected proof under the owner's commit lock.
func (q *HistoryQueue) ClaimBlockCheck(ctx context.Context, claim HistoryClaim) (func(domain.BlockRef) error, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	q.store.mu.RLock()
	defer q.store.mu.RUnlock()
	d, err := q.load(true)
	if err != nil {
		return nil, err
	}
	j, err := q.claimed(&d, claim, true)
	if err != nil {
		return nil, err
	}
	anchors, err := q.historyReadAnchors(d, j, claim.Height)
	if err != nil {
		return nil, err
	}
	if err = ctx.Err(); err != nil {
		return nil, err
	}
	identity := historyQueueDisk{Chain: d.Chain, DatasetID: d.DatasetID, Revision: d.Revision}
	var checkMu sync.Mutex
	lookup := q.historyProofLookup(identity)
	return func(block domain.BlockRef) error {
		if err := ctx.Err(); err != nil {
			return err
		}
		if err := anchors.checkProofHeader(block); err != nil || block.Number == anchors.height {
			return err
		}
		checkMu.Lock()
		defer checkMu.Unlock()
		q.store.mu.RLock()
		defer q.store.mu.RUnlock()
		if q.store.closed || q.store.failed {
			return ErrOwnerReopenRequired
		}
		return checkHistoryProofNeighbors(block, lookup)
	}, nil
}

func (q *HistoryQueue) historyReadAnchors(d historyQueueDisk, j *HistoryJob, height uint64) (historyReadAnchors, error) {
	anchors := historyReadAnchors{
		chain: d.Chain, height: height, lastHash: j.LastHash,
		baseline: j.Baseline, current: q.store.durable.Block,
	}
	var err error
	if height < ^uint64(0) {
		anchors.successor, err = q.historyNeighbor(d, height+1)
		if err != nil {
			return historyReadAnchors{}, err
		}
	}
	if height > 0 {
		anchors.predecessor, err = q.historyNeighbor(d, height-1)
		if err != nil {
			return historyReadAnchors{}, err
		}
	}
	return anchors, nil
}

func (q *HistoryQueue) historyNeighbor(d historyQueueDisk, height uint64) (domain.BlockRef, error) {
	var saved historyBlockHeader
	err := q.readLocked(historyFactKey(d.DatasetID, d.Revision, height), &saved)
	if errors.Is(err, pebble.ErrNotFound) {
		return domain.BlockRef{}, nil
	}
	if err != nil {
		return domain.BlockRef{}, err
	}
	if len(saved.Blocks) != 1 || saved.Blocks[0].Block.Number != height || saved.Blocks[0].Block.ChainKey != d.Chain {
		return domain.BlockRef{}, errors.New("HISTORY_FACT_CORRUPT")
	}
	return saved.Blocks[0].Block, nil
}

// Facts in this revision are immutable. Cache hits only: a concurrent claim
// can commit a previously missing neighbor while the proof is being fetched.
// The caller holds the store lock and serializes access to the lookup.
func (q *HistoryQueue) historyProofLookup(d historyQueueDisk) func(uint64) (domain.BlockRef, error) {
	known := make(map[uint64]domain.BlockRef)
	return func(height uint64) (domain.BlockRef, error) {
		if block, ok := known[height]; ok {
			return block, nil
		}
		block, err := q.historyNeighbor(d, height)
		if err == nil && block.ChainKey != "" {
			known[height] = block
		}
		return block, err
	}
}

func checkHistoryProofNeighbors(block domain.BlockRef, lookup func(uint64) (domain.BlockRef, error)) error {
	known, err := lookup(block.Number)
	if err != nil {
		return err
	}
	if err = checkCommittedProofHeader(block, known); err != nil {
		return err
	}
	if block.Number > 0 {
		parent, err := lookup(block.Number - 1)
		if err != nil {
			return err
		}
		if err = checkHistoryLink(parent, block); err != nil {
			return err
		}
	}
	if block.Number < ^uint64(0) {
		child, err := lookup(block.Number + 1)
		if err != nil {
			return err
		}
		return checkHistoryLink(block, child)
	}
	return nil
}

func checkHistoryLink(parent, child domain.BlockRef) error {
	if parent.ChainKey == "" || child.ChainKey == "" {
		return nil
	}
	if child.ChainKey != parent.ChainKey || child.ParentHash != parent.Hash {
		return ErrHistoryParentDiscontinuity
	}
	if child.TimestampMS < parent.TimestampMS {
		return ErrHistoryTimestampDiscontinuity
	}
	return nil
}

func (a historyReadAnchors) check(block domain.BlockRef) error {
	if block.ChainKey != a.chain || block.Number != a.height {
		return ErrHistoryClaim
	}
	if a.lastHash != "" && block.ParentHash != a.lastHash {
		return ErrHistoryParentDiscontinuity
	}
	if err := checkHistoryAnchor(block, a.baseline); err != nil {
		return err
	}
	if a.current != a.baseline {
		if err := checkHistoryAnchor(block, a.current); err != nil {
			return err
		}
	}
	if err := checkHistoryLink(block, a.successor); err != nil {
		return err
	}
	return checkHistoryLink(a.predecessor, block)
}

func (a historyReadAnchors) checkProofHeader(block domain.BlockRef) error {
	if block.ChainKey != a.chain {
		return ErrHistoryClaim
	}
	if block.Number == a.height {
		return a.check(block)
	}
	for _, anchor := range [...]domain.BlockRef{a.baseline, a.current} {
		if err := checkHistoryAnchor(block, anchor); err != nil {
			return err
		}
	}
	for _, neighbor := range [...]domain.BlockRef{a.predecessor, a.successor} {
		if (block.Number == neighbor.Number || block.Hash == neighbor.Hash) && neighbor.ChainKey != "" {
			if err := checkCommittedProofHeader(block, neighbor); err != nil {
				return err
			}
		}
	}
	return nil
}

func checkCommittedProofHeader(block, known domain.BlockRef) error {
	if known.ChainKey != "" && block != known {
		return ErrHistoryParentDiscontinuity
	}
	return nil
}
func (q *HistoryQueue) rawReceiptLocked(group string) (HistoryRawReceipt, error) {
	var p HistoryRawReceipt
	if !validHistoryID(group) {
		return p, errors.New("HISTORY_RAW_GROUP")
	}
	if e := q.readLocked(historyReceiptKey(group), &p); e != nil {
		return p, e
	}
	id := p.CommitID
	p.CommitID = ""
	expected, e := domain.Hash(p)
	p.CommitID = id
	if e != nil || p.Version != 1 || p.Group != group || id != expected ||
		!validHistoryID(p.DatasetID) || !validHistoryID(p.Revision) ||
		p.DatasetID != p.Claim.DatasetID || p.Revision != p.Claim.Revision ||
		p.Block.Number != p.Claim.Height || p.Block.ChainKey != q.options.Chain {
		return p, errors.New("HISTORY_RAW_PROOF_CORRUPT")
	}
	var header historyBlockHeader
	for _, v := range []struct {
		key      []byte
		digest   string
		hasBlock bool
	}{
		{historyFactKey(p.DatasetID, p.Revision, p.Block.Number), p.FactsDigest, true},
		{historyCandidateKey(p.DatasetID, p.Revision, p.Block.Number), p.CatalogDigest, false},
	} {
		raw, c, e := q.store.db.Get(v.key)
		if e != nil {
			return p, e
		}
		same := historyDigest(raw) == v.digest
		if same && v.hasBlock {
			same = json.Unmarshal(raw, &header) == nil && len(header.Blocks) == 1 &&
				header.Blocks[0].Block == p.Block
		}
		c.Close()
		if !same {
			return p, errors.New("HISTORY_RAW_PROOF_CONTENT")
		}
	}
	return p, nil
}
func (q *HistoryQueue) RawReceipt(ctx context.Context, group string) (HistoryRawReceipt, error) {
	if e := ctx.Err(); e != nil {
		return HistoryRawReceipt{}, e
	}
	q.store.mu.RLock()
	defer q.store.mu.RUnlock()
	if _, e := q.load(true); e != nil {
		return HistoryRawReceipt{}, e
	}
	return q.rawReceiptLocked(group)
}

func (q *HistoryQueue) confirmedRawReceiptLocked(receipt HistoryRawReceipt) (HistoryRawReceipt, error) {
	saved, err := q.rawReceiptLocked(receipt.Group)
	if err != nil {
		return saved, err
	}
	a, _ := json.Marshal(saved)
	b, _ := json.Marshal(receipt)
	if !bytes.Equal(a, b) {
		return saved, errors.New("HISTORY_RAW_PROOF_UNCONFIRMED")
	}
	return saved, nil
}

// RawCandidates reads the projection belonging to an exact durable receipt,
// even if the live history scope has since moved to a different dataset.
func (q *HistoryQueue) RawCandidates(ctx context.Context, receipt HistoryRawReceipt) ([]HistoryCandidate, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	q.store.mu.RLock()
	defer q.store.mu.RUnlock()
	if _, err := q.load(true); err != nil {
		return nil, err
	}
	saved, err := q.confirmedRawReceiptLocked(receipt)
	if err != nil {
		return nil, err
	}
	var out []HistoryCandidate
	err = q.readLocked(historyCandidateKey(saved.DatasetID, saved.Revision, saved.Block.Number), &out)
	return out, err
}

// PreviousReplayInput resolves a raw input through its durable owner receipt.
// A fresh-read retry or an absent index sends the claim back to the source.
func (q *HistoryQueue) PreviousReplayInput(ctx context.Context, claim HistoryClaim) (HistoryRawReceipt, ingest.RawRef, error) {
	var receipt HistoryRawReceipt
	var raw ingest.RawRef
	if err := ctx.Err(); err != nil {
		return receipt, raw, err
	}
	q.store.mu.RLock()
	defer q.store.mu.RUnlock()
	d, err := q.load(true)
	if err != nil {
		return receipt, raw, err
	}
	job, err := q.claimed(&d, claim, true)
	if err != nil {
		return receipt, raw, err
	}
	if job.requiresFreshRead() {
		return receipt, raw, nil
	}
	var input historyReplayInput
	if err := q.readLocked(historyReplayKey(claim.Height), &input); err != nil {
		if errors.Is(err, pebble.ErrNotFound) {
			return receipt, raw, nil
		}
		return receipt, raw, err
	}
	receipt, err = q.rawReceiptLocked(input.Group)
	if err != nil {
		return receipt, raw, err
	}
	if receipt.Block.Number != claim.Height || !validHistoryID(input.RawID) {
		return receipt, raw, errors.New("HISTORY_RAW_REPLAY_INDEX")
	}
	if receipt.DatasetID == claim.DatasetID && receipt.Revision == claim.Revision {
		return receipt, raw, nil
	}
	for _, pin := range receipt.Pins {
		if pin.Raw.ID == input.RawID && pin.Raw.Owner.Height == claim.Height {
			return receipt, pin.Raw, nil
		}
	}
	return receipt, raw, errors.New("HISTORY_RAW_REPLAY_INDEX")
}

// BackfillReplayInputs indexes owner receipts committed before the replay
// index existed. Existing entries win, including ones staged in this batch.
func (q *HistoryQueue) BackfillReplayInputs(ctx context.Context, kind string, limit int) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	if kind == "" || limit < 1 || limit > 128 {
		return errors.New("HISTORY_RAW_PAGE")
	}
	q.store.mu.Lock()
	defer q.store.mu.Unlock()
	d, err := q.load(true)
	if err != nil || d.ReplayBackfillDone {
		return err
	}
	iter, err := q.store.db.NewIter(&pebble.IterOptions{
		LowerBound: []byte(historyReceiptPrefix), UpperBound: []byte("history/raw-receipts0"),
	})
	if err != nil {
		return err
	}
	defer iter.Close()
	batch := q.store.db.NewIndexedBatch()
	defer batch.Close()
	more := iter.First()
	if d.ReplayBackfillAfter != "" {
		more = iter.SeekGE(append(historyReceiptKey(d.ReplayBackfillAfter), 0))
	}
	for scanned := 0; more && scanned < limit; scanned++ {
		if err = ctx.Err(); err != nil {
			return err
		}
		group := strings.TrimPrefix(string(iter.Key()), historyReceiptPrefix)
		var row struct {
			Block domain.BlockRef
			Pins  []HistoryRawPin
		}
		if !validHistoryID(group) || json.Unmarshal(iter.Value(), &row) != nil {
			return errors.New("HISTORY_RAW_PROOF_CORRUPT")
		}
		if err = q.indexLegacyReplayInput(batch, &d, group, row.Block.Number, row.Pins, kind); err != nil {
			return err
		}
		d.ReplayBackfillAfter = group
		more = iter.Next()
	}
	if err = iter.Error(); err != nil {
		return err
	}
	if !more {
		d.ReplayBackfillAfter = ""
		d.ReplayBackfillDone = true
	}
	return q.save(ctx, d, batch)
}

func (q *HistoryQueue) indexLegacyReplayInput(batch *pebble.Batch, d *historyQueueDisk, group string, height uint64, pins []HistoryRawPin, kind string) error {
	for _, pin := range pins {
		if pin.Raw.Owner.ProviderID != kind || pin.Raw.Owner.Height != height || pin.Raw.Owner.Chain != d.Chain {
			continue
		}
		key := historyReplayKey(height)
		_, closer, err := batch.Get(key)
		if err == nil {
			return closer.Close()
		}
		if !errors.Is(err, pebble.ErrNotFound) {
			return err
		}
		value, err := json.Marshal(historyReplayInput{Group: group, RawID: pin.Raw.ID})
		if err != nil {
			return err
		}
		bytes := len(key) + len(value)
		if bytes > q.options.MaxBytes-d.Bytes {
			return nil
		}
		// Verify the immutable receipt and both projections before exposing
		// any input to the history worker. It checks the raw archive on use.
		if _, err = q.rawReceiptLocked(group); err != nil {
			return err
		}
		if err = batch.Set(key, value, nil); err != nil {
			return err
		}
		d.Bytes += bytes
		return nil
	}
	return nil
}

func checkHistoryAnchor(block, anchor domain.BlockRef) error {
	if anchor.ChainKey == "" {
		return nil
	}
	if block.ChainKey != anchor.ChainKey ||
		((block.Number == anchor.Number || block.Hash == anchor.Hash) && block != anchor) {
		return ErrHistoryBaselineAnchor
	}
	if (block.Number < anchor.Number && block.TimestampMS > anchor.TimestampMS) ||
		(block.Number > anchor.Number && block.TimestampMS < anchor.TimestampMS) {
		return ErrHistoryTimestampDiscontinuity
	}
	if anchor.Number > 0 && block.Number == anchor.Number-1 {
		if block.Hash != anchor.ParentHash {
			return ErrHistoryBaselineAnchor
		}
	}
	if block.Number > 0 && block.Number-1 == anchor.Number {
		if block.ParentHash != anchor.Hash {
			return ErrHistoryBaselineAnchor
		}
	}
	return nil
}

// RawReceiptPage scans at most limit immutable receipts, including acknowledged
// ones. A caller keeps next only for a bounded maintenance pass, never as proof.
// A page can return verified receipts and a continuation alongside an error
// for a damaged receipt. The damaged receipt remains unacknowledged.
func (q *HistoryQueue) RawReceiptPage(ctx context.Context, after string, limit int) (pending []HistoryRawReceipt, next string, err error) {
	if e := ctx.Err(); e != nil {
		return nil, "", e
	}
	if limit < 1 || limit > 128 || after != "" && !validHistoryID(after) {
		return nil, "", errors.New("HISTORY_RAW_PAGE")
	}
	q.store.mu.RLock()
	defer q.store.mu.RUnlock()
	if _, e := q.load(true); e != nil {
		return nil, "", e
	}
	it, e := q.store.db.NewIter(&pebble.IterOptions{LowerBound: []byte(historyReceiptPrefix), UpperBound: []byte("history/raw-receipts0")})
	if e != nil {
		return nil, "", e
	}
	defer it.Close()
	ok := it.First()
	if after != "" {
		ok = it.SeekGE(append(historyReceiptKey(after), 0))
	}
	scanned := 0
	for ok && scanned < limit {
		if e := ctx.Err(); e != nil {
			return nil, "", e
		}
		group := strings.TrimPrefix(string(it.Key()), historyReceiptPrefix)
		next = group
		scanned++
		ack, c, e := q.store.db.Get([]byte("history/raw-acks/" + group))
		if e == nil {
			var receipt struct{ CommitID string }
			acknowledged := json.Unmarshal(it.Value(), &receipt) == nil &&
				validHistoryID(receipt.CommitID) && bytes.Equal(ack, []byte(receipt.CommitID))
			c.Close()
			if acknowledged {
				ok = it.Next()
				continue
			}
		} else if !errors.Is(e, pebble.ErrNotFound) {
			return nil, "", e
		}
		p, e := q.rawReceiptLocked(group)
		if e != nil {
			err = errors.Join(err, fmt.Errorf("history raw receipt %s: %w", group, e))
		} else {
			pending = append(pending, p)
		}
		ok = it.Next()
	}
	if e = it.Error(); e != nil {
		return nil, "", errors.Join(err, e)
	}
	if !ok && err == nil {
		next = ""
	}
	return pending, next, err
}
func (q *HistoryQueue) AcknowledgeRaw(ctx context.Context, p HistoryRawReceipt) error {
	q.store.mu.Lock()
	defer q.store.mu.Unlock()
	if e := ctx.Err(); e != nil {
		return e
	}
	if _, e := q.load(true); e != nil {
		return e
	}
	if _, e := q.confirmedRawReceiptLocked(p); e != nil {
		return e
	}
	batch := q.store.db.NewBatch()
	defer batch.Close()
	if e := batch.Set([]byte("history/raw-acks/"+p.Group), []byte(p.CommitID), nil); e != nil {
		return e
	}
	if e := ctx.Err(); e != nil {
		return e
	}
	return q.store.commitOwnerBatch(batch)
}

func (q *HistoryQueue) Chain() string { return q.options.Chain }
