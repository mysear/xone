package reducer

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/cockroachdb/pebble"

	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
)

func historyBlock(height uint64) domain.BlockRef {
	return domain.BlockRef{ChainKey: "evm:31337", Number: height, Hash: fmt.Sprintf("0x%064x", height),
		ParentHash: fmt.Sprintf("0x%064x", max(height, 1)-1), TimestampMS: 1000}
}

func historyBatch(height uint64) domain.FactBatch {
	return domain.FactBatch{SchemaVersion: 1, DecoderVersion: "uniswap-v2/1", Blocks: []domain.FactBlock{{Block: historyBlock(height)}}}
}
func historyBaseline(t *testing.T) domain.Snapshot {
	t.Helper()
	block := historyBlock(100)
	pools := []domain.Pool{{
		ChainKey: block.ChainKey, PoolID: "0x" + strings.Repeat("03", 20),
		Token0: "0x" + strings.Repeat("01", 20), Token1: "0x" + strings.Repeat("02", 20),
		Protocol: "uniswap-v2", AdapterVersion: "uniswap-v2/1", TokenBehavior: "standard",
		Reserve0: "1000000", Reserve1: "2000000", FeeNumerator: 3, FeeDenominator: 1000,
	}}
	snapshot, err := domain.NewCurrentStateBaseline(block, pools, "chain-parser-go", 1, block.Number)
	if err != nil {
		t.Fatal(err)
	}
	snapshot.Reference.WriterEpoch = 1
	snapshot.Reference.OnlineGeneration = 1
	snapshot.Reference.JournalSeq = 1
	return snapshot
}
func historyQueue(t *testing.T, s *Store, maxJobs int) *HistoryQueue {
	t.Helper()
	q, e := s.OpenHistoryQueue(HistoryQueueOptions{Chain: "evm:31337", DatasetID: strings.Repeat("de", 32), MaxJobs: maxJobs})
	if e != nil {
		t.Fatal(e)
	}
	return q
}

func TestAcceptanceFixedHistoryJobPreservesBacklogAndFencesReopen(t *testing.T) {
	const height = 50
	ctx := t.Context()
	dir := t.TempDir()
	open := func() *Store {
		t.Helper()
		s, err := Open(dir, "chain-parser-go", 1, 128)
		if err != nil {
			t.Fatal(err)
		}
		return s
	}
	queue := func(store *Store) *HistoryQueue {
		t.Helper()
		q, err := store.OpenHistoryQueue(HistoryQueueOptions{
			Chain: "evm:31337", DatasetID: strings.Repeat("de", 32), AcceptanceFixedHeight: height,
		})
		if err != nil {
			t.Fatal(err)
		}
		return q
	}
	s := open()
	baseline := historyBaseline(t)
	baseline.HistoryGaps = []domain.Gap{{From: 1, To: 99, Reason: "HEAD_FIRST_HISTORY_DECOUPLED"}}
	if err := s.InstallBaseline(baseline); err != nil {
		t.Fatal(err)
	}
	q := queue(s)
	stale, err := q.Claim(ctx, time.Now())
	if err != nil || stale.Height != height || stale.From != height {
		t.Fatalf("fixed claim = %+v, error = %v", stale, err)
	}
	if err := s.Close(); err != nil {
		t.Fatal(err)
	}
	s = open()
	defer s.Close()
	q = queue(s)
	if err := q.Complete(ctx, stale, historyBatch(height), nil); !errors.Is(err, ErrHistoryClaim) {
		t.Fatalf("old claim survived restart: %v", err)
	}
	claim, err := q.Claim(ctx, time.Now())
	if err != nil || claim.Height != height {
		t.Fatalf("reopened claim = %+v, error = %v", claim, err)
	}
	if err := q.Complete(ctx, claim, historyBatch(height), nil); err != nil {
		t.Fatal(err)
	}
	status, err := q.Status(ctx)
	if err != nil || status.AcceptanceFixedHeight != height || status.Complete || len(status.Covered) != 1 ||
		status.Covered[0].From != height || status.Covered[0].To != height || status.BacklogBlocks != 99 {
		t.Fatalf("fixed history lost or reported undisclosed coverage: %+v, error = %v", status, err)
	}
	if _, err := q.Claim(ctx, time.Now()); !errors.Is(err, ErrHistoryIdle) {
		t.Fatalf("claimed outside fixed height: %v", err)
	}
	if durable, gaps := s.DurableRefAndHistoryGaps(); durable != baseline.Reference || !reflect.DeepEqual(gaps, baseline.HistoryGaps) {
		t.Fatalf("history changed online owner: %+v, %+v", durable, gaps)
	}
}
func TestHistoryQueueReopenRevokesClaimsAndAtomicCompletion(t *testing.T) {
	dir := t.TempDir()
	s, e := Open(dir, "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	q := historyQueue(t, s, 8)
	ctx := context.Background()
	now := time.Now()
	if e = q.Enqueue(ctx, []domain.Gap{{From: 1, To: 1000000, Reason: "HEAD_FIRST_HISTORY_DECOUPLED"}}); e != nil {
		t.Fatal(e)
	}
	c, e := q.Claim(ctx, now)
	if e != nil || c.Height != 1 {
		t.Fatal(c, e)
	}
	if e = s.Close(); e != nil {
		t.Fatal(e)
	}
	s, e = Open(dir, "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	defer s.Close()
	q = historyQueue(t, s, 8)
	if e = q.Complete(ctx, c, historyBatch(1), nil); !errors.Is(e, ErrHistoryClaim) {
		t.Fatalf("stale claim: %v", e)
	}
	c, e = q.Claim(ctx, now)
	if e != nil || c.Height != 1 {
		t.Fatal(c, e)
	}
	if e = q.Complete(ctx, c, historyBatch(1), []HistoryCandidate{{PoolID: "candidate", Protocol: "uniswap-v2"}}); e != nil {
		t.Fatal(e)
	}
	if e = q.Complete(ctx, c, historyBatch(1), nil); !errors.Is(e, ErrHistoryClaim) {
		t.Fatal("duplicate completion", e)
	}
	if e = q.Enqueue(ctx, []domain.Gap{{From: 1, To: 1000000}}); e != nil {
		t.Fatal(e)
	}
	status, e := q.Status(ctx)
	if e != nil || len(status.Jobs) != 1 || status.Jobs[0].Next != 2 || status.FactBlocks != 1 || len(status.Covered) != 1 || status.Covered[0].To != 1 {
		t.Fatal(status, e)
	}
	got, e := q.Facts(ctx, 1)
	if e != nil || got.Blocks[0].Block.Number != 1 {
		t.Fatal(got, e)
	}
	candidates, e := q.Candidates(ctx, 1)
	if e != nil || len(candidates) != 1 {
		t.Fatal(candidates, e)
	}
}
func TestHistoryQueueOverlapCapacityCancelRetryAndFencing(t *testing.T) {
	s, e := Open(t.TempDir(), "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	defer s.Close()
	q := historyQueue(t, s, 2)
	ctx := context.Background()
	now := time.Now()
	if e = q.Enqueue(ctx, []domain.Gap{{From: 10, To: 20}, {From: 15, To: 30}, {From: 40, To: 50}}); e != nil {
		t.Fatal(e)
	}
	before, _ := q.Status(ctx)
	if len(before.Jobs) != 2 || before.Jobs[0].From != 10 || before.Jobs[0].To != 30 || before.Jobs[1].From != 40 {
		t.Fatal("overlapping ranges were not coalesced", before.Jobs)
	}
	if e = q.Enqueue(ctx, []domain.Gap{{From: 60, To: 70}}); !errors.Is(e, ErrHistoryCapacity) {
		t.Fatal(e)
	}
	after, _ := q.Status(ctx)
	if len(before.Jobs) != len(after.Jobs) {
		t.Fatal("partial enqueue")
	}
	canceled, cancel := context.WithCancel(ctx)
	cancel()
	if e = q.Enqueue(canceled, []domain.Gap{{From: 1, To: 2}}); !errors.Is(e, context.Canceled) {
		t.Fatal(e)
	}
	claim, e := q.Claim(ctx, now)
	if e != nil || claim.Height != 10 {
		t.Fatal(claim, e)
	}
	if _, e = q.Claim(ctx, now); !errors.Is(e, ErrHistoryIdle) {
		t.Fatal("parallel claim", e)
	}
	if e = q.Retry(ctx, claim, now.Add(time.Hour), "SOURCE_UNAVAILABLE"); e != nil {
		t.Fatal(e)
	}
	other, e := q.Claim(ctx, now)
	if e != nil || other.Height != 40 {
		t.Fatal(other, e)
	}
	if e = q.Retry(ctx, other, now.Add(time.Hour), "SOURCE_UNAVAILABLE"); e != nil {
		t.Fatal(e)
	}
	if _, e = q.Claim(ctx, now); !errors.Is(e, ErrHistoryIdle) {
		t.Fatal(e)
	}
	q2 := historyQueue(t, s, 2)
	if _, e = q.Claim(ctx, now.Add(2*time.Hour)); !errors.Is(e, ErrHistoryClaim) {
		t.Fatal("old handle", e)
	}
	status, e := q2.Status(ctx)
	if e != nil || status.Jobs[0].Attempts != 1 || status.Jobs[0].LastError != "SOURCE_UNAVAILABLE" {
		t.Fatal(status, e)
	}
	retry, e := q2.Claim(ctx, now.Add(2*time.Hour))
	if e != nil || retry.PreviousError != "SOURCE_UNAVAILABLE" {
		t.Fatal(retry, e)
	}
	encoded, e := json.Marshal(retry)
	var receiptClaim HistoryClaim
	if e != nil || json.Unmarshal(encoded, &receiptClaim) != nil || receiptClaim.PreviousError != "" || receiptClaim.Token != retry.Token {
		t.Fatal("runtime retry metadata changed the durable receipt claim", receiptClaim, e)
	}
}

func TestHistoryQueueKeepsFreshReadUntilTheFailedHeightAdvances(t *testing.T) {
	ctx := t.Context()
	dir := t.TempDir()
	store, err := Open(dir, "chain-parser-go", 1, 128)
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = store.Close() }()
	queue := historyQueue(t, store, 8)
	if err = queue.Enqueue(ctx, []domain.Gap{{From: 1, To: 2}}); err != nil {
		t.Fatal(err)
	}
	for height := uint64(1); height <= 2; height++ {
		claim, err := queue.Claim(ctx, time.Now())
		if err != nil || claim.Height != height {
			t.Fatal(claim, err)
		}
		group, _ := domain.Hash(claim)
		ref := ingest.RawRef{ID: group, Digest: group, Owner: ingest.Owner{
			Chain: queue.Chain(), Height: height, ProviderID: "native-history",
		}}
		raw := HistoryRawGroup{ID: group, Pins: []HistoryRawPin{{Raw: ref, Reference: group}}, ReplayInput: ref.ID}
		if err = queue.Complete(ctx, claim, historyBatch(height), nil, raw); err != nil {
			t.Fatal(err)
		}
	}
	dataset, _ := domain.Hash("history fresh-read retry projection")
	if err = queue.BindDataset(ctx, dataset, domain.LegacyV2SwapDecoder, store.DurableRef()); err != nil {
		t.Fatal(err)
	}
	claim, err := queue.Claim(ctx, time.Now())
	if err != nil || claim.Height != 1 {
		t.Fatal(claim, err)
	}
	if _, ref, err := queue.PreviousReplayInput(ctx, claim); err != nil || ref.ID == "" {
		t.Fatalf("previous input was not available: %v, %v", ref, err)
	}
	if err = queue.Retry(ctx, claim, time.Now(), HistoryArchiveReprojectionRetry); err != nil {
		t.Fatal(err)
	}
	claim, err = queue.Claim(ctx, time.Now())
	if err != nil || claim.Height != 1 {
		t.Fatal(claim, err)
	}
	const rateLimited = "HISTORY_SOURCE_RATE_LIMITED"
	if err = queue.Retry(ctx, claim, time.Now(), rateLimited); err != nil {
		t.Fatal(err)
	}
	if err = store.Close(); err != nil {
		t.Fatal(err)
	}
	reopened, err := Open(dir, "chain-parser-go", 1, 128)
	if err != nil {
		t.Fatal(err)
	}
	store = reopened
	queue, err = store.OpenHistoryQueue(HistoryQueueOptions{Chain: "evm:31337", DatasetID: dataset, MaxJobs: 8})
	if err != nil {
		t.Fatal(err)
	}
	claim, err = queue.Claim(ctx, time.Now())
	if err != nil || claim.Height != 1 || claim.PreviousError != rateLimited {
		t.Fatal(claim, err)
	}
	if _, ref, err := queue.PreviousReplayInput(ctx, claim); err != nil || ref.ID != "" {
		t.Fatalf("old input was reused after the rate limit and reopen: %v, %v", ref, err)
	}
	if err = queue.Complete(ctx, claim, historyBatch(1), nil); err != nil {
		t.Fatal(err)
	}
	claim, err = queue.Claim(ctx, time.Now())
	if err != nil || claim.Height != 2 {
		t.Fatal(claim, err)
	}
	if _, ref, err := queue.PreviousReplayInput(ctx, claim); err != nil || ref.ID == "" || ref.Owner.Height != 2 {
		t.Fatalf("next height lost its replay input: %v, %v", ref, err)
	}
}

func TestHistoryQueueRejectsCorruptPersistedJobState(t *testing.T) {
	dir := t.TempDir()
	s, err := Open(dir, "chain-parser-go", 1, 128)
	if err != nil {
		t.Fatal(err)
	}
	q := historyQueue(t, s, 8)
	if err := q.Enqueue(context.Background(), []domain.Gap{{From: 1, To: 2}}); err != nil {
		t.Fatal(err)
	}
	s.Close()
	s, err = Open(dir, "chain-parser-go", 1, 128)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	corrupt := historyQueueDisk{
		Version: 2, Chain: "evm:31337", Owner: "chain-parser-go", Assignment: 1,
		DatasetID: strings.Repeat("de", 32), Revision: strings.Repeat("ab", 32), OwnerScope: "scope",
		Jobs: []HistoryJob{{From: 1, To: 2, Next: 4, Reason: "corrupt"}},
	}
	raw, err := json.Marshal(corrupt)
	if err != nil {
		t.Fatal(err)
	}
	if err := s.db.Set(historyQueueKey, raw, pebble.Sync); err != nil {
		t.Fatal(err)
	}
	s.Close()
	s, err = Open(dir, "chain-parser-go", 1, 128)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	_, err = s.OpenHistoryQueue(HistoryQueueOptions{Chain: "evm:31337", DatasetID: strings.Repeat("de", 32), MaxJobs: 8})
	if !errors.Is(err, ErrHistoryState) {
		t.Fatalf("corrupt persisted job accepted: %v", err)
	}
}
func TestHistoryQueueOnlyHistoryAndBoundedFacts(t *testing.T) {
	s, e := Open(t.TempDir(), "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	defer s.Close()
	snap := historyBaseline(t)
	if e = s.InstallBaseline(snap); e != nil {
		t.Fatal(e)
	}
	q, e := s.OpenHistoryQueue(HistoryQueueOptions{Chain: "evm:31337", DatasetID: strings.Repeat("de", 32), MaxBlockBytes: 32})
	if e != nil {
		t.Fatal(e)
	}
	ctx := context.Background()
	if e = q.EnqueueBaseline(ctx, snap); e != nil {
		t.Fatal(e)
	}
	if e = q.Enqueue(ctx, []domain.Gap{{From: 1, To: 2}}); e != nil {
		t.Fatal(e)
	}
	c, e := q.Claim(ctx, time.Now())
	if e != nil {
		t.Fatal(e)
	}
	if e = q.Complete(ctx, c, historyBatch(1), nil); !errors.Is(e, ErrHistoryCapacity) {
		t.Fatal(e)
	}
	got, _ := s.Current()
	if got.Reference != snap.Reference || got.Pools[0].Reserve0 != snap.Pools[0].Reserve0 {
		t.Fatal("history changed online")
	}
	st, _ := q.Status(ctx)
	if st.FactBlocks != 0 || st.Jobs[0].Next != 1 {
		t.Fatal(st)
	}
}

func TestHistoryQueueLongGapCapacityPreservesOnlineProgress(t *testing.T) {
	const gapEnd = 2_592_000
	const retainedBlocks = 256
	const writeCycles = 8
	ctx := context.Background()
	dir := t.TempDir()
	snapshot := historyBaseline(t)
	snapshot.Reference.Block = historyBlock(gapEnd + 1)
	snapshot.HistoryGaps = []domain.Gap{{From: 1, To: gapEnd, Reason: "HEAD_FIRST_HISTORY_DECOUPLED"}}
	options := HistoryQueueOptions{
		Chain: "evm:31337", DatasetID: strings.Repeat("de", 32), MaxJobs: writeCycles + 2,
	}
	for height := uint64(1); height <= retainedBlocks; height++ {
		data, err := json.Marshal(historyBatch(height))
		if err != nil {
			t.Fatal(err)
		}
		options.MaxBytes += len(data) + len("null")
	}

	for cycle := 0; cycle <= writeCycles; cycle++ {
		func() {
			store, err := Open(dir, "chain-parser-go", 1, 128)
			if err != nil {
				t.Fatal(err)
			}
			defer store.Close()
			if cycle != 0 {
				if store.DurableRef() != snapshot.Reference {
					t.Fatal("online reference changed after reopen", store.DurableRef())
				}
				snapshot.Reference.Block = historyBlock(snapshot.Reference.Block.Number + 1)
				snapshot.Reference.OnlineGeneration++
				snapshot.Reference.JournalSeq++
			}
			if err = store.InstallBaseline(snapshot); err != nil {
				t.Fatal(err)
			}
			queue, err := store.OpenHistoryQueue(options)
			if err != nil {
				t.Fatal(err)
			}
			from := uint64(cycle*retainedBlocks/writeCycles + 1)
			through := min(from+retainedBlocks/writeCycles-1, retainedBlocks)
			for height := from; height <= through; height++ {
				claim, err := queue.Claim(ctx, time.Now())
				if err != nil || claim.Height != height {
					t.Fatal(claim, err)
				}
				if err = queue.Complete(ctx, claim, historyBatch(height), nil); err != nil {
					t.Fatal(height, err)
				}
			}
			if cycle == writeCycles-1 {
				claim, err := queue.Claim(ctx, time.Now())
				if err != nil || claim.Height != retainedBlocks+1 {
					t.Fatal(claim, err)
				}
				if err = queue.Complete(ctx, claim, historyBatch(claim.Height), nil); !errors.Is(err, ErrHistoryCapacity) {
					t.Fatal("expected aggregate capacity rejection", err)
				}
				if err = queue.Retry(ctx, claim, time.Now().Add(time.Hour), "HISTORY_CAPACITY_RETRY"); err != nil {
					t.Fatal(err)
				}
				if _, err = queue.Facts(ctx, claim.Height); !errors.Is(err, pebble.ErrNotFound) {
					t.Fatal("rejected facts should be absent", err)
				}
			}
			status, err := queue.Status(ctx)
			if err != nil || status.FactBlocks != through || len(status.Covered) != 1 || status.Covered[0].To != through ||
				len(status.Gaps) == 0 || status.Gaps[0].From != through+1 || status.Gaps[0].To != gapEnd+1 {
				t.Fatal(status, err)
			}
			if through == retainedBlocks && (status.Bytes != options.MaxBytes || status.Gaps[0].Reason != "HISTORY_CAPACITY_RETRY") {
				t.Fatal("capacity state changed", status)
			}
			online, ready := store.Current()
			if !ready || online.Reference != snapshot.Reference || online.Pools[0].Reserve0 != snapshot.Pools[0].Reserve0 {
				t.Fatal("history affected the online baseline", online.Reference, ready)
			}
		}()
	}
}

func TestHistoryQueueRecoversBaselineDeclarationWithoutStartupReplay(t *testing.T) {
	dir := t.TempDir()
	s, e := Open(dir, "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	snap := historyBaseline(t)
	snap.HistoryGaps = []domain.Gap{{From: 1, To: snap.Reference.Block.Number - 1, Reason: "HEAD_FIRST_HISTORY_DECOUPLED"}}
	if e = s.InstallBaseline(snap); e != nil {
		t.Fatal(e)
	}
	// Crash window: online baseline was durable before the main thread enqueued.
	if e = s.Close(); e != nil {
		t.Fatal(e)
	}
	s, e = Open(dir, "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	defer s.Close()
	q := historyQueue(t, s, 8)
	st, e := q.Status(context.Background())
	if e != nil || st.PendingBaseline != nil || st.Complete || len(st.Gaps) != 1 ||
		st.Gaps[0] != (domain.Gap{From: 1, To: snap.Reference.Block.Number, Reason: "HEAD_FIRST_HISTORY_DECOUPLED"}) {
		t.Fatal(st, e)
	}
	if _, ready := s.Current(); ready {
		t.Fatal("history open created online authority")
	}
}

func TestHistoryQueueRecoversUnregisteredBaselineAfterHeadAdvance(t *testing.T) {
	t.Run("same canonical epoch", func(t *testing.T) {
		checkUnregisteredBaselineAfterHeadAdvance(t, false)
	})
	t.Run("replacement canonical epoch", func(t *testing.T) {
		checkUnregisteredBaselineAfterHeadAdvance(t, true)
	})
}

func TestHistoryClaimsExpireOnOwnerGenerationChange(t *testing.T) {
	store, err := Open(t.TempDir(), "chain-parser-go", 1, 128)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	baseline := historyBaseline(t)
	if err = store.InstallBaseline(baseline); err != nil {
		t.Fatal(err)
	}
	queue := historyQueue(t, store, 8)
	ctx := context.Background()
	now := time.Now()
	old, err := queue.Claim(ctx, now)
	if err != nil {
		t.Fatal(err)
	}
	baseline.Reference.OnlineGeneration++
	baseline.Reference.JournalSeq++
	if err = store.InstallBaseline(baseline); err != nil {
		t.Fatal(err)
	}
	if err = queue.Retry(ctx, old, now, "OLD_GENERATION"); !errors.Is(err, ErrHistoryRevision) {
		t.Fatalf("old claim remained authorized: %v", err)
	}
	fresh, err := queue.Claim(ctx, now)
	if err != nil || fresh.Height != old.Height || fresh.Revision != old.Revision || fresh.Token == old.Token {
		t.Fatalf("history claim after baseline change: %+v, error: %v", fresh, err)
	}
}

func TestHistoryQueueExtendsCompletedAdjacentRangeAtJobLimit(t *testing.T) {
	store, err := Open(t.TempDir(), "chain-parser-go", 1, 128)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	queue := historyQueue(t, store, 1)
	ctx := context.Background()
	if err = queue.Enqueue(ctx, []domain.Gap{{From: 1, To: 1}}); err != nil {
		t.Fatal(err)
	}
	claim, err := queue.Claim(ctx, time.Now())
	if err != nil {
		t.Fatal(err)
	}
	if err = queue.Complete(ctx, claim, historyBatch(1), nil); err != nil {
		t.Fatal(err)
	}
	if err = queue.Enqueue(ctx, []domain.Gap{{From: 2, To: 2}}); err != nil {
		t.Fatal(err)
	}
	claim, err = queue.Claim(ctx, time.Now())
	if err != nil || claim.From != 1 || claim.Height != 2 {
		t.Fatalf("extended claim: %+v, error: %v", claim, err)
	}
	if err = queue.Enqueue(ctx, []domain.Gap{{From: 3, To: 3}}); err != nil {
		t.Fatal(err)
	}
	if err = queue.Complete(ctx, claim, historyBatch(2), nil); err != nil {
		t.Fatal(err)
	}
	claim, err = queue.Claim(ctx, time.Now())
	if err != nil || claim.From != 1 || claim.Height != 3 {
		t.Fatalf("claim after extending an active job: %+v, error: %v", claim, err)
	}
	if err = queue.Complete(ctx, claim, historyBatch(3), nil); err != nil {
		t.Fatal(err)
	}
	status, err := queue.Status(ctx)
	if err != nil || !status.Complete || len(status.Covered) != 1 ||
		status.Covered[0].From != 1 || status.Covered[0].To != 3 {
		t.Fatalf("coverage after extending completed job: %+v, error: %v", status, err)
	}
}

func TestHistoryQueueRegistersDisjointBaselineRangesWithOneActiveSlot(t *testing.T) {
	store, err := Open(t.TempDir(), "chain-parser-go", 1, 128)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	snapshot := historyBaseline(t)
	snapshot.HistoryGaps = []domain.Gap{
		{From: 1, To: 1, Reason: "HEAD_FIRST_HISTORY_DECOUPLED"},
		{From: 3, To: 3, Reason: "HEAD_FIRST_HISTORY_DECOUPLED"},
	}
	if err = store.InstallBaseline(snapshot); err != nil {
		t.Fatal(err)
	}
	queue := historyQueue(t, store, 1)
	ctx := context.Background()
	for _, height := range []uint64{1, 3, snapshot.Reference.Block.Number} {
		claim, err := queue.Claim(ctx, time.Now())
		if err != nil || claim.Height != height {
			t.Fatalf("claim for block %d: %+v, error: %v", height, claim, err)
		}
		if err = queue.Complete(ctx, claim, historyBatch(height), nil); err != nil {
			t.Fatal(err)
		}
	}
	status, err := queue.Status(ctx)
	if err != nil || !status.Complete || status.ActiveJobs != 0 || len(status.Covered) != 3 ||
		status.PendingBaseline != nil || status.BacklogBlocks != 0 {
		t.Fatalf("status after completing disjoint ranges: %+v, error: %v", status, err)
	}
}

func checkUnregisteredBaselineAfterHeadAdvance(t *testing.T, replaceEpoch bool) {
	t.Helper()
	dir := t.TempDir()
	s, err := Open(dir, "chain-parser-go", 1, 128)
	if err != nil {
		t.Fatal(err)
	}
	baseline := historyBaseline(t)
	if err = s.InstallBaseline(baseline); err != nil {
		s.Close()
		t.Fatal(err)
	}
	next := clone(baseline)
	next.Reference.JournalSeq++
	next.Reference.Block.Number++
	next.Reference.Block.ParentHash = baseline.Reference.Block.Hash
	next.Reference.Block.Hash = "0x" + strings.Repeat("cd", 32)
	if replaceEpoch {
		next.Reference.CanonicalEpoch++
		next.Reference.OnlineGeneration++
		err = s.InstallBaseline(next)
	} else {
		err = s.Commit(next)
	}
	if err != nil {
		s.Close()
		t.Fatal(err)
	}
	if err = s.Close(); err != nil {
		t.Fatal(err)
	}
	s, err = Open(dir, "chain-parser-go", 1, 128)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	q := historyQueue(t, s, 1)
	status, err := q.Status(context.Background())
	if err != nil || status.PendingBaseline != nil || len(status.Gaps) != 1 ||
		status.Gaps[0].From != baseline.Reference.Block.Number || status.Gaps[0].To != next.Reference.Block.Number {
		t.Fatalf("history declarations after restart: %+v, error: %v", status.Gaps, err)
	}
}
func TestHistoryQueueProcessExitDurability(t *testing.T) {
	if dir := os.Getenv("XONE_HISTORY_CRASH_TEST"); dir != "" {
		s, e := Open(dir, "chain-parser-go", 1, 128)
		if e != nil {
			t.Fatal(e)
		}
		q := historyQueue(t, s, 8)
		ctx := context.Background()
		if e = q.Enqueue(ctx, []domain.Gap{{From: 1, To: 1000000}}); e != nil {
			t.Fatal(e)
		}
		claim, e := q.Claim(ctx, time.Now())
		if e != nil {
			t.Fatal(e)
		}
		if e = q.Complete(ctx, claim, historyBatch(1), nil); e != nil {
			t.Fatal(e)
		}
		if _, e = q.Claim(ctx, time.Now()); e != nil {
			t.Fatal(e)
		}
		os.Exit(0) // Deliberately skip DB and runtime Close after synced writes.
	}
	dir := t.TempDir()
	child := exec.Command(os.Args[0], "-test.run=^TestHistoryQueueProcessExitDurability$")
	child.Env = append(os.Environ(), "XONE_HISTORY_CRASH_TEST="+dir)
	if out, e := child.CombinedOutput(); e != nil {
		t.Fatalf("child: %v %s", e, out)
	}
	s, e := Open(dir, "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	defer s.Close()
	q := historyQueue(t, s, 8)
	st, e := q.Status(context.Background())
	if e != nil || st.FactBlocks != 1 || st.Jobs[0].Next != 2 || st.Jobs[0].Token != "" {
		t.Fatal(st, e)
	}
	c, e := q.Claim(context.Background(), time.Now())
	if e != nil || c.Height != 2 {
		t.Fatal(c, e)
	}
}
func TestHistoryQueueExpiredClaimCannotCompleteOrReleaseNewClaim(t *testing.T) {
	s, e := Open(t.TempDir(), "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	defer s.Close()
	q := historyQueue(t, s, 8)
	ctx := context.Background()
	if e = q.Enqueue(ctx, []domain.Gap{{From: 1, To: 2}}); e != nil {
		t.Fatal(e)
	}
	old, e := q.Claim(ctx, time.Now())
	if e != nil {
		t.Fatal(e)
	}
	fresh, e := q.Claim(ctx, time.Now().Add(time.Hour))
	if e != nil {
		t.Fatal(e)
	}
	if e = q.Complete(ctx, old, historyBatch(1), nil); !errors.Is(e, ErrHistoryClaim) {
		t.Fatal(e)
	}
	if e = q.Retry(ctx, old, time.Now(), "CANCELED"); !errors.Is(e, ErrHistoryClaim) {
		t.Fatal(e)
	}
	if e = q.Complete(ctx, fresh, historyBatch(1), nil); e != nil {
		t.Fatal(e)
	}
}

func TestHistoryQueueRejectsBrokenBaselineAnchorAndAdjacentBlocks(t *testing.T) {
	s, e := Open(t.TempDir(), "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	defer s.Close()
	ctx := context.Background()
	snap := historyBaseline(t)
	snap.Reference.Block = historyBlock(3)
	snap.Reference.Block.ParentHash = "0x" + strings.Repeat("cd", 32)
	snap.Reference.Block.TimestampMS = 2000
	snap.HistoryGaps = []domain.Gap{{From: 1, To: 2}}
	if e = s.InstallBaseline(snap); e != nil {
		t.Fatal(e)
	}
	q := historyQueue(t, s, 8)
	if e = q.EnqueueBaseline(ctx, snap); e != nil {
		t.Fatal(e)
	}
	c, e := q.Claim(ctx, time.Now())
	if e != nil {
		t.Fatal(e)
	}
	if e = q.Complete(ctx, c, historyBatch(1), nil); e != nil {
		t.Fatal(e)
	}
	c, e = q.Claim(ctx, time.Now())
	if e != nil {
		t.Fatal(e)
	}
	check, e := q.ClaimBlockCheck(ctx, c)
	if e != nil {
		t.Fatal(e)
	}
	if e = check(historyBatch(2).Blocks[0].Block); !errors.Is(e, ErrHistoryBaselineAnchor) {
		t.Fatal("read bounds missed the invalid baseline boundary", e)
	}
	ancestor := historyBatch(1).Blocks[0].Block
	if e = check(ancestor); e != nil {
		t.Fatal("committed predecessor could not qualify the proof", e)
	}
	ancestor.TimestampMS++
	if e = check(ancestor); !errors.Is(e, ErrHistoryParentDiscontinuity) {
		t.Fatal("proof accepted different metadata at a committed predecessor", e)
	}
	successor := snap.Reference.Block
	successor.Hash = "0x" + strings.Repeat("ef", 32)
	if e = check(successor); !errors.Is(e, ErrHistoryBaselineAnchor) {
		t.Fatal("proof accepted another branch at the committed successor", e)
	}
	if e = q.Complete(ctx, c, historyBatch(2), nil); !errors.Is(e, ErrHistoryBaselineAnchor) {
		t.Fatal("unexpected result for suffix not linking to declared online baseline", e)
	}
	now := time.Now()
	if e = q.Retry(ctx, c, now.Add(time.Hour), "ANCHOR_RETRY"); e != nil {
		t.Fatal(e)
	}
	if _, e = q.Claim(ctx, now); !errors.Is(e, ErrHistoryIdle) {
		t.Fatal("skipped a blocked predecessor", e)
	}
	status, e := q.Status(ctx)
	if e != nil || len(status.Covered) != 1 || status.Covered[0].To != 1 ||
		len(status.Gaps) != 1 || status.Gaps[0] != (domain.Gap{From: 2, To: 3, Reason: "ANCHOR_RETRY"}) {
		t.Fatal("blocked ancestry changed history coverage", status, e)
	}
}

func TestHistoryProofCannotCrossAConflictWithANonAdjacentCommittedBlock(t *testing.T) {
	store, err := Open(t.TempDir(), "chain-parser-go", 1, 128)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	ctx := t.Context()
	queue := historyQueue(t, store, 8)
	if err = queue.Enqueue(ctx, []domain.Gap{{From: 1, To: 1}, {From: 3, To: 3}}); err != nil {
		t.Fatal(err)
	}
	now := time.Now()
	first, err := queue.Claim(ctx, now)
	if err != nil || first.Height != 1 {
		t.Fatal(first, err)
	}
	if err = queue.Retry(ctx, first, now.Add(time.Hour), "HISTORY_SOURCE_RETRY"); err != nil {
		t.Fatal(err)
	}
	later, err := queue.Claim(ctx, now)
	if err != nil || later.Height != 3 {
		t.Fatal(later, err)
	}
	third := historyBatch(3)
	third.Blocks[0].Block.Hash = "0x" + strings.Repeat("cd", 32)
	if err = queue.Complete(ctx, later, third, nil); err != nil {
		t.Fatal(err)
	}
	first, err = queue.Claim(ctx, now.Add(time.Hour))
	if err != nil || first.Height != 1 {
		t.Fatal(first, err)
	}
	check, err := queue.ClaimBlockCheck(ctx, first)
	if err != nil {
		t.Fatal(err)
	}
	committed := third.Blocks[0].Block
	conflict := committed
	conflict.Hash = "0x" + strings.Repeat("ef", 32)
	if err = check(conflict); !errors.Is(err, ErrHistoryParentDiscontinuity) {
		t.Fatal("read accepted a conflicting settlement header", err)
	}
	if err = check(committed); err != nil {
		t.Fatal("read rejected the committed settlement header", err)
	}
	groupID := strings.Repeat("ca", 32)
	raw := ingest.RawRef{ID: groupID, Digest: groupID, Owner: ingest.Owner{Chain: queue.Chain(), Height: 1}}
	group := HistoryRawGroup{
		ID: groupID, Pins: []HistoryRawPin{{Raw: raw, Reference: groupID}}, ReplayInput: raw.ID,
		ProofBlocks: []domain.BlockRef{conflict},
	}
	if err = queue.Complete(ctx, first, historyBatch(1), nil, group); !errors.Is(err, ErrHistoryParentDiscontinuity) {
		t.Fatal("commit accepted a conflicting settlement header", err)
	}
	if _, err = queue.RawReceipt(ctx, groupID); !errors.Is(err, pebble.ErrNotFound) {
		t.Fatal("rejected proof became durable", err)
	}
	if _, err = queue.CurrentFacts(ctx, 1); !errors.Is(err, pebble.ErrNotFound) {
		t.Fatal("rejected facts became current", err)
	}
	group.ProofBlocks[0] = committed
	if err = queue.Complete(ctx, first, historyBatch(1), nil, group); err != nil {
		t.Fatal("failed commit advanced the cursor", err)
	}
}

func TestHistoryProofMustLinkToAnAdjacentCommittedFact(t *testing.T) {
	for _, tc := range []struct {
		name                string
		target, proof, fact uint64
	}{
		{"boundary after the target neighbor", 1, 2, 3},
		{"committed child beyond the target", 1, 3, 4},
		{"committed parent before the target", 5, 3, 2},
	} {
		t.Run(tc.name, func(t *testing.T) {
			store, err := Open(t.TempDir(), "chain-parser-go", 1, 128)
			if err != nil {
				t.Fatal(err)
			}
			defer store.Close()
			batch := func(height uint64) domain.FactBatch {
				facts := historyBatch(height)
				facts.Blocks[0].Block.Hash = fmt.Sprintf("0x%064x", height)
				facts.Blocks[0].Block.ParentHash = fmt.Sprintf("0x%064x", height-1)
				facts.Blocks[0].Block.TimestampMS = height * 1000
				return facts
			}
			ctx := t.Context()
			queue := historyQueue(t, store, 8)
			now := time.Now()
			if err = queue.Enqueue(ctx, []domain.Gap{{From: tc.fact, To: tc.fact}}); err != nil {
				t.Fatal(err)
			}
			neighbor, err := queue.Claim(ctx, now)
			if err != nil || neighbor.Height != tc.fact {
				t.Fatal(neighbor, err)
			}
			if err = queue.Complete(ctx, neighbor, batch(tc.fact), nil); err != nil {
				t.Fatal(err)
			}
			if err = queue.Enqueue(ctx, []domain.Gap{{From: tc.target, To: tc.target}}); err != nil {
				t.Fatal(err)
			}
			first, err := queue.Claim(ctx, now)
			if err != nil || first.Height != tc.target {
				t.Fatal(first, err)
			}
			check, err := queue.ClaimBlockCheck(ctx, first)
			if err != nil {
				t.Fatal(err)
			}
			supporting := batch(tc.proof).Blocks[0].Block
			conflicting := supporting
			if tc.fact > tc.proof {
				conflicting.Hash = "0x" + strings.Repeat("cd", 32)
			} else {
				conflicting.ParentHash = "0x" + strings.Repeat("cd", 32)
			}
			if err = check(conflicting); !errors.Is(err, ErrHistoryParentDiscontinuity) {
				t.Fatal("read accepted a proof crossing a committed boundary", err)
			}
			if err = check(supporting); err != nil {
				t.Fatal("read rejected a linking proof header", err)
			}
			groupID := strings.Repeat("ca", 32)
			raw := ingest.RawRef{ID: groupID, Digest: groupID, Owner: ingest.Owner{Chain: queue.Chain(), Height: tc.target}}
			group := HistoryRawGroup{
				ID: groupID, Pins: []HistoryRawPin{{Raw: raw, Reference: groupID}}, ReplayInput: raw.ID,
				ProofBlocks: []domain.BlockRef{conflicting},
			}
			if err = queue.Complete(ctx, first, batch(tc.target), nil, group); !errors.Is(err, ErrHistoryParentDiscontinuity) {
				t.Fatal("commit accepted a proof crossing a committed boundary", err)
			}
			if _, err = queue.RawReceipt(ctx, groupID); !errors.Is(err, pebble.ErrNotFound) {
				t.Fatal("rejected proof became durable", err)
			}
			group.ProofBlocks[0] = supporting
			if err = queue.Complete(ctx, first, batch(tc.target), nil, group); err != nil {
				t.Fatal("linking proof failed to commit", err)
			}
		})
	}
}

func TestManualHistoryRangeUsesTheOnlineBlockAsAnAnchor(t *testing.T) {
	s, err := Open(t.TempDir(), "chain-parser-go", 1, 128)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	snap := historyBaseline(t)
	if err = s.InstallBaseline(snap); err != nil {
		t.Fatal(err)
	}
	q := historyQueue(t, s, 8)
	ctx := context.Background()
	height := snap.Reference.Block.Number
	if err = q.Enqueue(ctx, []domain.Gap{{From: height, To: height}}); err != nil {
		t.Fatal(err)
	}
	claim, err := q.Claim(ctx, time.Now())
	if err != nil {
		t.Fatal(err)
	}
	batch := historyBatch(height)
	batch.Blocks[0].Block.Hash = "0x" + strings.Repeat("ad", 32)
	err = q.Complete(ctx, claim, batch, nil)
	if err == nil || err.Error() != "HISTORY_BASELINE_ANCHOR_MISMATCH" {
		t.Fatalf("conflicting block returned %v", err)
	}
	batch.Blocks[0].Block = snap.Reference.Block
	if err = q.Complete(ctx, claim, batch, nil); err != nil {
		t.Fatal(err)
	}
}

func TestHistoryQueueRejectsRegressingBlockTimeWithoutAdvancingCoverage(t *testing.T) {
	s, err := Open(t.TempDir(), "chain-parser-go", 1, 128)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	baseline := historyBaseline(t)
	baseline.Reference.Block.TimestampMS = 2000
	if err = s.InstallBaseline(baseline); err != nil {
		t.Fatal(err)
	}
	q := historyQueue(t, s, 8)
	ctx := context.Background()
	if err = q.Enqueue(ctx, []domain.Gap{{From: 1, To: 2}}); err != nil {
		t.Fatal(err)
	}
	first, err := q.Claim(ctx, time.Now())
	if err != nil {
		t.Fatal(err)
	}
	parent := historyBatch(1)
	parent.Blocks[0].Block.TimestampMS = 2000
	if err = q.Complete(ctx, first, parent, nil); err != nil {
		t.Fatal(err)
	}
	next, err := q.Claim(ctx, time.Now())
	if err != nil {
		t.Fatal(err)
	}
	child := historyBatch(2)
	err = q.Complete(ctx, next, child, nil)
	if err == nil || err.Error() != "HISTORY_TIMESTAMP_DISCONTINUITY" {
		t.Fatalf("time regression returned %v", err)
	}
	child.Blocks[0].Block.TimestampMS = 2000
	if err = q.Complete(ctx, next, child, nil); err != nil {
		t.Fatal(err)
	}
}

func TestHistoryQueueSuccessfulOldFactsDoNotChangeOnline(t *testing.T) {
	s, e := Open(t.TempDir(), "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	defer s.Close()
	snap := historyBaseline(t)
	if e = s.InstallBaseline(snap); e != nil {
		t.Fatal(e)
	}
	q := historyQueue(t, s, 8)
	ctx := context.Background()
	if e = q.Enqueue(ctx, []domain.Gap{{From: 1, To: 1}}); e != nil {
		t.Fatal(e)
	}
	c, e := q.Claim(ctx, time.Now())
	if e != nil {
		t.Fatal(e)
	}
	if e = q.Complete(ctx, c, historyBatch(1), []HistoryCandidate{{PoolID: "new-history-pool", Protocol: "uniswap-v2"}}); e != nil {
		t.Fatal(e)
	}
	got, ready := s.Current()
	if !ready || got.Reference != snap.Reference || len(got.Pools) != len(snap.Pools) || got.Pools[0].Reserve0 != snap.Pools[0].Reserve0 {
		t.Fatal("old history mutated online state")
	}
}

func TestHistoryQueueExpiredUnreplacedClaimCanPersistRetry(t *testing.T) {
	s, e := Open(t.TempDir(), "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	defer s.Close()
	q := historyQueue(t, s, 8)
	ctx := context.Background()
	if e = q.Enqueue(ctx, []domain.Gap{{From: 1, To: 1}}); e != nil {
		t.Fatal(e)
	}
	c, e := q.Claim(ctx, time.Now().Add(-time.Hour))
	if e != nil {
		t.Fatal(e)
	}
	if e = q.Complete(ctx, c, historyBatch(1), nil); !errors.Is(e, ErrHistoryClaim) {
		t.Fatal(e)
	}
	if e = q.Retry(ctx, c, time.Now().Add(time.Minute), "SOURCE_TIMEOUT"); e != nil {
		t.Fatal("unreplaced expired claim lost its persistent retry", e)
	}
	st, e := q.Status(ctx)
	if e != nil || st.Jobs[0].Attempts != 1 || st.Jobs[0].Token != "" {
		t.Fatal(st, e)
	}
}

func TestHistoryReviewCanonicalRevisionInvalidatesDoneAndClaim(t *testing.T) {
	s, e := Open(t.TempDir(), "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	defer s.Close()
	a := historyBaseline(t)
	a.HistoryGaps = []domain.Gap{{From: 1, To: 2}}
	if e = s.InstallBaseline(a); e != nil {
		t.Fatal(e)
	}
	q := historyQueue(t, s, 8)
	ctx := context.Background()
	first, e := q.Claim(ctx, time.Now())
	if e != nil {
		t.Fatal(e)
	}
	if e = q.Complete(ctx, first, historyBatch(1), nil); e != nil {
		t.Fatal(e)
	}
	old, e := q.Claim(ctx, time.Now())
	if e != nil {
		t.Fatal(e)
	}
	b := a
	b.Reference.CanonicalEpoch++
	b.Reference.OnlineGeneration++
	b.Reference.JournalSeq++
	b.Reference.Block.Hash = "0x" + strings.Repeat("cd", 32)
	if e = s.InstallBaseline(b); e != nil {
		t.Fatal(e)
	}
	if e = q.EnqueueBaseline(ctx, b); e != nil {
		t.Fatal(e)
	}
	t.Run("old-claim", func(t *testing.T) {
		if e = q.Complete(ctx, old, historyBatch(2), nil); e == nil {
			t.Fatal("epoch A claim committed under epoch B")
		}
	})
	t.Run("coverage", func(t *testing.T) {
		st, e := q.Status(ctx)
		if e != nil || len(st.Covered) != 0 || st.FactBlocks != 0 || st.Complete || st.Jobs[0].Next != 1 {
			t.Fatal("old fork counted as current coverage", st, e)
		}
	})
}
func TestHistoryReviewCommitRechecksOwnerCanonicalBeforeEnqueueHook(t *testing.T) {
	s, e := Open(t.TempDir(), "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	defer s.Close()
	a := historyBaseline(t)
	a.HistoryGaps = []domain.Gap{{From: 1, To: 1}}
	if e = s.InstallBaseline(a); e != nil {
		t.Fatal(e)
	}
	q := historyQueue(t, s, 8)
	c, e := q.Claim(context.Background(), time.Now())
	if e != nil {
		t.Fatal(e)
	}
	b := a
	b.Reference.CanonicalEpoch++
	b.Reference.OnlineGeneration++
	b.Reference.JournalSeq++
	b.Reference.Block.Hash = "0x" + strings.Repeat("cd", 32)
	if e = s.InstallBaseline(b); e != nil {
		t.Fatal(e)
	}
	if e = q.Complete(context.Background(), c, historyBatch(1), nil); e == nil {
		t.Fatal("canonical CAS gap accepted old facts before history hook")
	}
}
func TestHistoryReviewActualBatchUnknownIOPoisonsOwner(t *testing.T) {
	s, e := Open(t.TempDir(), "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	defer s.Close()
	q := historyQueue(t, s, 8)
	ctx := context.Background()
	if e = q.Enqueue(ctx, []domain.Gap{{From: 1, To: 1}}); e != nil {
		t.Fatal(e)
	}
	c, e := q.Claim(ctx, time.Now())
	if e != nil {
		t.Fatal(e)
	}
	uncertain := errors.New("history-commit-result-unknown")
	s.mu.Lock()
	s.commitFault = func(b *pebble.Batch) error {
		if e := b.Commit(pebble.Sync); e != nil {
			return e
		}
		return uncertain
	}
	s.mu.Unlock()
	if e = q.Complete(ctx, c, historyBatch(1), nil); !errors.Is(e, uncertain) || !s.NeedsReopen() {
		t.Fatal("history bypassed commitOwnerBatch", e, s.NeedsReopen())
	}
}

func TestHistoryReviewDatasetRebindRevokesClaimAndPreservesOldOwnership(t *testing.T) {
	s, e := Open(t.TempDir(), "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	defer s.Close()
	ctx := context.Background()
	q := historyQueue(t, s, 8)
	if e = q.Enqueue(ctx, []domain.Gap{{From: 1, To: 2}}); e != nil {
		t.Fatal(e)
	}
	c, e := q.Claim(ctx, time.Now())
	if e != nil {
		t.Fatal(e)
	}
	if e = q.Complete(ctx, c, historyBatch(1), nil); e != nil {
		t.Fatal(e)
	}
	old, e := q.Claim(ctx, time.Now())
	if e != nil {
		t.Fatal(e)
	}
	before, _ := q.Status(ctx)
	nextDataset, _ := domain.Hash("pool A+B; factory deployment v2")
	if e = q.BindDataset(ctx, nextDataset, domain.LegacyV2SwapDecoder, s.DurableRef()); e != nil {
		t.Fatal(e)
	}
	if e = q.Complete(ctx, old, historyBatch(2), nil); !errors.Is(e, ErrHistoryClaim) {
		t.Fatal("old dataset claim accepted", e)
	}
	st, e := q.Status(ctx)
	if e != nil || st.DatasetID == before.DatasetID || st.Complete || len(st.Covered) != 0 || st.Jobs[0].Next != 1 {
		t.Fatal(st, e)
	}
	archived, e := q.FactsAt(ctx, before.DatasetID, before.Revision, 1)
	if e != nil || archived.Blocks[0].Block.Number != 1 {
		t.Fatal("lost old dataset ownership", archived, e)
	}
	if _, e = q.Facts(ctx, 1); !errors.Is(e, pebble.ErrNotFound) {
		t.Fatal("old dataset exposed as current", e)
	}
}

func TestHistoryQueueRepeatedDatasetBindingRetainsOneCopy(t *testing.T) {
	ctx := context.Background()
	dir := t.TempDir()
	s, err := Open(dir, "chain-parser-go", 1, 128)
	if err != nil {
		t.Fatal(err)
	}
	defer func() { s.Close() }()
	q := historyQueue(t, s, 8)
	if err := q.Enqueue(ctx, []domain.Gap{{From: 1, To: 1}}); err != nil {
		t.Fatal(err)
	}
	current, err := q.Status(ctx)
	if err != nil {
		t.Fatal(err)
	}
	other, err := domain.Hash("another immutable history dataset")
	if err != nil {
		t.Fatal(err)
	}
	facts := historyBatch(1)
	candidates := []HistoryCandidate{{PoolID: "pool", Protocol: "uniswap-v2"}}
	claim, err := q.Claim(ctx, time.Now())
	if err != nil {
		t.Fatal(err)
	}
	if err := q.Complete(ctx, claim, facts, candidates); err != nil {
		t.Fatal(err)
	}
	var settledBytes int
	for cycle := 0; cycle < 8; cycle++ {
		for _, dataset := range []string{other, current.DatasetID} {
			if err := q.BindDataset(ctx, dataset, domain.LegacyV2SwapDecoder, s.DurableRef()); err != nil {
				t.Fatal(err)
			}
		}
		before, err := q.Status(ctx)
		if err != nil {
			t.Fatal(err)
		}
		if _, err = q.Claim(ctx, time.Now()); !errors.Is(err, ErrHistoryIdle) {
			t.Fatal("rebind scheduled an already covered block", err)
		}
		got, err := q.Facts(ctx, 1)
		if err != nil || !reflect.DeepEqual(got, facts) {
			t.Fatal("rebind lost the retained facts", got, err)
		}
		gotCandidates, err := q.Candidates(ctx, 1)
		if err != nil || !reflect.DeepEqual(gotCandidates, candidates) {
			t.Fatal("rebind lost the retained candidates", gotCandidates, err)
		}
		after, err := q.Status(ctx)
		if err != nil || after.Bytes != before.Bytes || after.FactBlocks != 1 || !after.Complete {
			t.Fatalf("replay changed capacity or coverage: before %v, after %v, error %v", before.Bytes, after, err)
		}
		if cycle == 1 {
			settledBytes = after.Bytes
		} else if cycle > 1 && after.Bytes != settledBytes {
			t.Fatalf("dataset switching grew storage from %v to %v", settledBytes, after.Bytes)
		}
	}
	if err := s.Close(); err != nil {
		t.Fatal(err)
	}
	s, err = Open(dir, "chain-parser-go", 1, 128)
	if err != nil {
		t.Fatal(err)
	}
	q = historyQueue(t, s, 8)
	reopened, err := q.Status(ctx)
	if err != nil || reopened.Bytes != settledBytes || !reopened.Complete {
		t.Fatalf("persisted capacity or coverage: %v, error %v", reopened, err)
	}
	stored, err := q.FactsAt(ctx, current.DatasetID, current.Revision, 1)
	if err != nil || stored.Blocks[0].Block != facts.Blocks[0].Block {
		t.Fatalf("committed facts changed after replay: %v, error %v", stored, err)
	}
}

func TestHistoryDatasetRebindDefersOverflowUntilClaimCapacityReturns(t *testing.T) {
	ctx := context.Background()
	dir := t.TempDir()
	s, err := Open(dir, "chain-parser-go", 1, 128)
	if err != nil {
		t.Fatal(err)
	}
	q := historyQueue(t, s, 1)
	for _, height := range []uint64{1, 3, 5} {
		if err = q.Enqueue(ctx, []domain.Gap{{From: height, To: height}}); err != nil {
			t.Fatal(err)
		}
		claim, claimErr := q.Claim(ctx, time.Now())
		if claimErr != nil || claim.Height != height {
			t.Fatal(claim, claimErr)
		}
		group, _ := domain.Hash(claim)
		ref := ingest.RawRef{ID: group, Digest: group, Owner: ingest.Owner{Chain: q.Chain(), Height: height, ProviderID: "native-history"}}
		input := HistoryRawGroup{ID: group, Pins: []HistoryRawPin{{Raw: ref, Reference: group}}}
		if height == 3 {
			input.ReplayInput = ref.ID
		}
		if err = q.Complete(ctx, claim, historyBatch(height), nil, input); err != nil {
			t.Fatal(err)
		}
	}
	old, err := q.Status(ctx)
	if err != nil {
		t.Fatal(err)
	}
	dataset, _ := domain.Hash("new historical event projection")
	if err = q.BindDataset(ctx, dataset, domain.LegacyV2SwapDecoder, s.DurableRef()); err != nil {
		t.Fatal(err)
	}
	status, err := q.Status(ctx)
	if err != nil || status.ActiveJobs != 1 || status.DeferredJobs != 2 ||
		status.DeferredBlocks != 2 || status.BacklogBlocks != 3 || status.FactBlocks != 0 {
		t.Fatal(status, err)
	}
	if _, err = q.FactsAt(ctx, old.DatasetID, old.Revision, 5); err != nil {
		t.Fatal("previous dataset facts were lost", err)
	}
	if err = q.BackfillReplayInputs(ctx, "native-history", 1); err != nil {
		t.Fatal(err)
	}
	migration, err := q.load(true)
	if err != nil || migration.ReplayBackfillAfter == "" || migration.ReplayBackfillDone {
		t.Fatal("migration did not checkpoint the first receipt", err)
	}
	if err = s.Close(); err != nil {
		t.Fatal(err)
	}
	reopened, err := Open(dir, "chain-parser-go", 1, 128)
	if err != nil {
		t.Fatal(err)
	}
	defer reopened.Close()
	q, err = reopened.OpenHistoryQueue(HistoryQueueOptions{Chain: "evm:31337", DatasetID: dataset, MaxJobs: 1})
	if err != nil {
		t.Fatal(err)
	}
	restoredMigration, err := q.load(true)
	if err != nil || restoredMigration.ReplayBackfillAfter != migration.ReplayBackfillAfter {
		t.Fatal("migration cursor was lost", err)
	}
	if err = q.BackfillReplayInputs(ctx, "native-history", 16); err != nil {
		t.Fatal(err)
	}
	finished, err := q.load(true)
	if err != nil || !finished.ReplayBackfillDone || finished.ReplayBackfillAfter != "" {
		t.Fatal("migration did not reach the end", err)
	}
	for i, height := range []uint64{1, 3, 5} {
		claim, claimErr := q.Claim(ctx, time.Now())
		if claimErr != nil || claim.Height != height {
			t.Fatal(claim, claimErr)
		}
		status, err = q.Status(ctx)
		if err != nil || status.ActiveJobs != 1 || status.DeferredJobs != 2-i {
			t.Fatal(status, err)
		}
		receipt, ref, replayErr := q.PreviousReplayInput(ctx, claim)
		if replayErr != nil || ref.ID == "" || ref.Owner.Height != height ||
			receipt.DatasetID != old.DatasetID || receipt.Revision != old.Revision {
			t.Fatal(receipt, ref, replayErr)
		}
		if err = q.Complete(ctx, claim, historyBatch(height), nil); err != nil {
			t.Fatal(err)
		}
		if _, _, replayErr = q.PreviousReplayInput(ctx, claim); !errors.Is(replayErr, ErrHistoryClaim) {
			t.Fatal("a completed claim could still resolve a replay input", replayErr)
		}
	}
	status, err = q.Status(ctx)
	if err != nil || !status.Complete || status.FactBlocks != 3 || status.BacklogBlocks != 0 {
		t.Fatal(status, err)
	}
}

func TestHistoryReviewBaselineHIsIndependentAndNeverSnapshotFactProof(t *testing.T) {
	dir := t.TempDir()
	s, e := Open(dir, "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	snap := historyBaseline(t)
	snap.HistoryGaps = nil
	if e = s.InstallBaseline(snap); e != nil {
		t.Fatal(e)
	}
	if e = s.Close(); e != nil {
		t.Fatal(e)
	}
	s, e = Open(dir, "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	defer s.Close()
	q := historyQueue(t, s, 8)
	st, e := q.Status(context.Background())
	if e != nil || st.Complete || len(st.Gaps) != 1 || st.Gaps[0].From != snap.Reference.Block.Number || st.Gaps[0].To != snap.Reference.Block.Number || st.Gaps[0].Reason != HistoryBaselineFactsGap {
		t.Fatal(st, e)
	}
	if _, e = q.Facts(context.Background(), snap.Reference.Block.Number); !errors.Is(e, pebble.ErrNotFound) {
		t.Fatal("snapshot pretended to collect facts", e)
	}
	c, e := q.Claim(context.Background(), time.Now())
	if e != nil {
		t.Fatal(e)
	}
	f := historyBatch(c.Height)
	f.Blocks[0].Block = snap.Reference.Block
	if e = q.Complete(context.Background(), c, f, nil); e != nil {
		t.Fatal(e)
	}
	st, e = q.Status(context.Background())
	if e != nil || !st.Complete || st.FactBlocks != 1 {
		t.Fatal(st, e)
	}
}

func TestHistoryReviewUnknownCommitRawProofSurvivesOwnerReopen(t *testing.T) {
	dir := t.TempDir()
	s, e := Open(dir, "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	q := historyQueue(t, s, 8)
	ctx := context.Background()
	if e = q.Enqueue(ctx, []domain.Gap{{From: 1, To: 1}}); e != nil {
		t.Fatal(e)
	}
	claim, e := q.Claim(ctx, time.Now())
	if e != nil {
		t.Fatal(e)
	}
	a, e := ingest.OpenArchive(t.TempDir(), ingest.ArchiveLimits{MaxBytes: 1 << 20, MaxRecords: 32, MaxRecordBytes: 1 << 16})
	if e != nil {
		t.Fatal(e)
	}
	defer a.Close()
	ref, e := a.PutPinned(ingest.Owner{Chain: "evm:31337", ProviderID: "public", Hash: "block-proof"}, []byte(`{"result":"raw"}`), "history-step-1")
	if e != nil {
		t.Fatal(e)
	}
	group, _ := domain.Hash("raw-capture-group-1")
	uncertain := errors.New("history-fsync-unknown")
	s.mu.Lock()
	s.commitFault = func(b *pebble.Batch) error {
		if e := b.Commit(pebble.Sync); e != nil {
			return e
		}
		return uncertain
	}
	s.mu.Unlock()
	if e = q.Complete(ctx, claim, historyBatch(1), nil, HistoryRawGroup{ID: group, Pins: []HistoryRawPin{{Raw: ref, Reference: "history-step-1"}}}); !errors.Is(e, uncertain) {
		t.Fatal(e)
	}
	if _, e = q.RawReceipt(ctx, group); !errors.Is(e, ErrOwnerReopenRequired) {
		t.Fatal("uncertain DB authorized pin release", e)
	}
	records, _ := a.RawRecords()
	if records[0].ActiveReferences != 1 {
		t.Fatal(records)
	}
	s.Close()
	s, e = Open(dir, "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	defer s.Close()
	q = historyQueue(t, s, 8)
	proof, e := q.RawReceipt(ctx, group)
	if e != nil || !reflect.DeepEqual(proof.Claim, claim) || len(proof.Pins) != 1 || proof.Pins[0].Raw != ref {
		t.Fatal(proof, e)
	}
	if e = a.ReleaseRaw(ref, proof.Pins[0].Reference); e != nil {
		t.Fatal(e)
	}
	if e = q.AcknowledgeRaw(ctx, proof); e != nil {
		t.Fatal(e)
	}
}

func TestHistoryReviewQueueRequiresExplicitDatasetIdentity(t *testing.T) {
	s, e := Open(t.TempDir(), "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	defer s.Close()
	if _, e = s.OpenHistoryQueue(HistoryQueueOptions{Chain: "evm:31337"}); !errors.Is(e, ErrHistoryDataset) {
		t.Fatal("unbound queue may claim coverage without pool/factory/decoder identity", e)
	}
	if s.NeedsReopen() {
		t.Fatal("missing dataset validation poisoned owner")
	}
}
