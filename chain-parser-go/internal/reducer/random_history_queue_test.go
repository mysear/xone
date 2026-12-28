package reducer

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"maps"
	"math"
	"math/rand"
	"reflect"
	"slices"
	"testing"
	"time"

	"github.com/cockroachdb/pebble"

	"xone/chain-parser-go/internal/domain"
)

func TestRandomHistoryQueueAgainstBlockSet(t *testing.T) {
	seeds := []int64{0x51a7_2026, 0x9e37_79b9, 0xc0ffee}
	results := make([]map[string]int, len(seeds))
	t.Run("streams", func(t *testing.T) {
		for i, seed := range seeds {
			t.Run(fmt.Sprintf("seed_%x", seed), func(t *testing.T) {
				t.Parallel()
				results[i] = runRandomHistoryQueue(t, seed)
				t.Logf("actions: %v", results[i])
			})
		}
	})
	total := map[string]int{}
	for _, counts := range results {
		for action, n := range counts {
			total[action] += n
		}
	}

	t.Logf("total actions: %v", total)
	for action, minimum := range map[string]int{
		"enqueue": 100, "split": 100, "merge": 100, "dedup": 100,
		"max": 100, "throughMax": 100, "claim": 100, "complete": 100, "duplicate": 100,
		"retry": 100, "cancel": 100, "staleComplete": 100, "staleRetry": 100,
		"canceledWrite": 100, "reclaimCanceled": 100, "reclaimFailed": 100,
		"restart": 30, "commitFailure": 30, "beforeCommit": 1, "afterCommit": 1,
		"generation": 30, "generationComplete": 30, "generationRetry": 30,
	} {
		if total[action] < minimum {
			t.Errorf("%s occurred %d times, want at least %d", action, total[action], minimum)
		}
	}
}

type historyRetryExpectation struct {
	attempts  uint64
	at        time.Time
	code      string
	reclaimed bool
}

func runRandomHistoryQueue(t *testing.T, seed int64) map[string]int {
	ctx := t.Context()
	dir := t.TempDir()
	rng := rand.New(rand.NewSource(seed))
	counts := map[string]int{}
	step := -1
	fail := func(format string, args ...any) {
		t.Helper()
		t.Fatalf("seed=%x step=%d: %s", seed, step, fmt.Sprintf(format, args...))
	}
	must := func(err error) {
		t.Helper()
		if err != nil {
			fail("unexpected error: %v", err)
		}
	}
	open := func() *Store {
		s, err := Open(dir, "chain-parser-go", 1, 128)
		must(err)
		return s
	}
	s := open()
	defer func() { must(s.Close()) }()
	baseline := historyBaseline(t)
	const head = uint64(math.MaxUint64 - 1)
	baseline.Reference.Block = historyBlock(head)
	baseline.HistoryGaps = []domain.Gap{{From: 0, To: 95, Reason: "initial"}}
	must(s.InstallBaseline(baseline))
	ready := true
	q := historyQueue(t, s, 256)

	// Each declared height belongs to exactly one set. No interval arithmetic
	// or job construction from the implementation is used to predict coverage.
	pending := map[uint64]bool{head: true}
	done := map[uint64]bool{}
	retries := map[uint64]historyRetryExpectation{}
	declare := func(from, to uint64) {
		for n := from; n <= to; n++ {
			if !done[n] {
				pending[n] = true
			}
		}
	}
	declare(0, 95)
	record := func(n uint64) {
		if !pending[n] || done[n] {
			fail("unexpected or duplicate commit at %d", n)
		}
		delete(pending, n)
		delete(retries, n)
		done[n] = true
	}
	match := func(label string, gaps []domain.Gap, want map[uint64]bool) {
		t.Helper()
		seen := 0
		for i, g := range gaps {
			if g.From > g.To || g.To == math.MaxUint64 || i > 0 && gaps[i-1].To >= g.From {
				fail("%s has invalid or duplicate range %+v", label, g)
			}
			for n := g.From; n <= g.To; n++ {
				if !want[n] {
					fail("unexpected %s height %d", label, n)
				}
				seen++
			}
		}
		if seen != len(want) {
			fail("%s covers %d heights, want %d", label, seen, len(want))
		}
	}

	var active HistoryClaim
	var state HistoryQueueStatus
	checkOnline := func() {
		t.Helper()
		ref, gaps := s.DurableRefAndHistoryGaps()
		if ref != baseline.Reference || !slices.Equal(gaps, baseline.HistoryGaps) {
			fail("online owner changed: %+v gaps=%v", ref, gaps)
		}
		current, ok := s.Current()
		currentRef, refReady := s.CurrentReference()
		if ok != ready || refReady != ready || currentRef != current.Reference ||
			ready && !reflect.DeepEqual(current, baseline) ||
			!ready && !reflect.DeepEqual(current, domain.Snapshot{}) {
			fail("current changed: ready=%v want=%v snapshot=%+v", ok, ready, current)
		}
		raw, c, err := s.db.Get([]byte("online/current"))
		must(err)
		expected, err := json.Marshal(baseline)
		same := bytes.Equal(raw, expected)
		must(c.Close())
		must(err)
		if !same {
			fail("durable online snapshot changed")
		}
	}
	check := func() {
		t.Helper()
		checkOnline()
		st, err := q.Status(ctx)
		must(err)
		match("pending", st.Gaps, pending)
		match("covered", st.Covered, done)
		if st.BacklogBlocks != uint64(len(pending)) || st.FactBlocks != uint64(len(done)) ||
			st.UnqueuedBlocks != 0 || st.ScopeStale || st.Complete != (len(pending) == 0) {
			fail("wrong watermarks: pending=%d/%d done=%d/%d", st.BacklogBlocks, len(pending), st.FactBlocks, len(done))
		}
		leases, waiting := 0, 0
		for _, j := range st.Jobs {
			if j.Token != "" {
				leases++
				if j.Token != active.Token || j.Next != active.Height || j.From != active.From || j.Until.IsZero() {
					fail("unexpected claim at %d", j.Next)
				}
			} else if !j.Until.IsZero() {
				fail("orphaned lease for %d", j.Next)
			}
			if !j.Done {
				r := retries[j.Next]
				if j.Attempts != r.attempts || !j.RetryAt.Equal(r.at) || j.LastError != r.code {
					fail("retry metadata at %d: got %+v want %+v", j.Next, j, r)
				}
				if r.code != "" {
					waiting++
				}
			}
		}
		if waiting != len(retries) || leases > 1 || (leases == 1) != (active.Token != "") {
			fail("lost claim or retry state: leases=%d waiting=%d", leases, waiting)
		}
		state = st
	}
	check()

	// Compare the actual keys as well as Status: e.g. Status masks a stale
	// generation's token, and leaked facts might not advance the watermark.
	contents := func() map[string]string {
		it, err := s.db.NewIter(&pebble.IterOptions{LowerBound: []byte("history/"), UpperBound: []byte("history0")})
		must(err)
		out := map[string]string{}
		for ok := it.First(); ok; ok = it.Next() {
			out[string(it.Key())] = string(it.Value())
		}
		must(it.Close())
		return out
	}
	reject := func(label string, want error, op func() error) {
		t.Helper()
		before, raw := state, contents()
		err := op()
		if err == nil || (!errors.Is(err, want) && err.Error() != want.Error()) {
			fail("%s returned %v, want %v", label, err, want)
		}
		check()
		if !reflect.DeepEqual(before, state) || !maps.Equal(raw, contents()) {
			fail("%s changed persistent history or queue status", label)
		}
		counts[label]++
	}
	stale := func(c HistoryClaim, kind string, want error) {
		reject(kind+"Complete", want, func() error { return q.Complete(ctx, c, historyBatch(c.Height), nil) })
		reject(kind+"Retry", want, func() error { return q.Retry(ctx, c, time.Time{}, "STALE") })
	}
	facts := func(height uint64) {
		f, err := q.Facts(ctx, height)
		if done[height] {
			if err != nil || len(f.Blocks) != 1 || f.Blocks[0].Block != historyBlock(height) {
				fail("missing or incorrect fact at %d: %v", height, err)
			}
		} else if !errors.Is(err, pebble.ErrNotFound) {
			fail("unexpected fact at pending height %d: %v", height, err)
		}
	}
	reopen := func(c HistoryClaim, committed bool) {
		before := state
		must(s.Close())
		s = open()
		ready = false // Open restores the durable owner but never grants live authority.
		checkOnline()
		q = historyQueue(t, s, 256)
		check()
		if !committed {
			for i := range before.Jobs {
				before.Jobs[i].Token = ""
				before.Jobs[i].Until = time.Time{}
			}
			if !reflect.DeepEqual(before, state) {
				fail("reopen lost claimed job or altered progress at %d", c.Height)
			}
		}
		facts(c.Height)
		stale(c, "stale", ErrHistoryClaim)
	}
	// Claim checks lease liveness against the wall clock in Complete. A logical
	// clock safely ahead of it keeps scheduling reproducible on slow machines.
	now := time.Now().UTC().Add(time.Hour)
	used := map[string]bool{}
	claim := func() {
		c, err := q.Claim(ctx, now)
		must(err)
		r := retries[c.Height]
		if c.Token == "" || used[c.Token] || !pending[c.Height] || done[c.Height] || now.Before(r.at) ||
			c.Attempts == nil || *c.Attempts != r.attempts || c.PreviousError != r.code {
			fail("invalid claim at %d, err=%q expected retry=%+v", c.Height, c.PreviousError, r)
		}
		used[c.Token] = true
		active = c
		check()
		counts["claim"]++
		// A restart or generation change can reissue a claim with the
		// same retry metadata. Only count its first successful reissue.
		if r.code != "" && !r.reclaimed {
			if r.code == HistoryCanceledRetry {
				counts["reclaimCanceled"]++
			} else {
				counts["reclaimFailed"]++
			}
			r.reclaimed = true
			retries[c.Height] = r
		}
	}
	// history_runtime.go:248,453-464: Pause gates Tick and cancels the
	// running context in the service. There is no reducer Pause operation.
	// Lines 393-394,416-442 release a canceled claim on an independent
	// context with zero RetryAt. history_queue.go:1397 preserves Attempts.
	retry := func(c HistoryClaim, canceled bool) {
		r := retries[c.Height]
		if canceled {
			canceledCtx, cancel := context.WithCancel(ctx)
			cancel()
			active = c
			reject("canceledWrite", context.Canceled, func() error { return q.Complete(canceledCtx, c, historyBatch(c.Height), nil) })
			active = HistoryClaim{}
			r.at = time.Time{}
			r.code = HistoryCanceledRetry
		} else {
			r.at = now.Add(time.Duration(1+rng.Intn(10)) * time.Second)
			r.code = "HISTORY_SOURCE_RETRY"
			r.attempts++
		}
		must(q.Retry(ctx, c, r.at, r.code))
		r.reclaimed = false
		retries[c.Height] = r
		check()
		// Probe immediately. Another job may run during backoff; this
		// height must remain unavailable until its own retry time.
		runnable := false
		for _, j := range state.Jobs {
			if !j.Done && !now.Before(retries[j.Next].at) {
				runnable = true
			}
		}
		if runnable {
			claim()
		} else {
			reject("backoffIdle", ErrHistoryIdle, func() error { _, err := q.Claim(ctx, now); return err })
		}
		stale(c, "stale", ErrHistoryClaim)
		if canceled {
			counts["cancel"]++
		} else {
			counts["retry"]++
		}
	}
	tail := uint64(96)
	enqueue := func() {
		// First declare an interior singleton. The enclosing declaration
		// must contribute both uncovered sides while retaining that job.
		mid := tail + 1 + uint64(rng.Intn(3))
		end := mid + 1 + uint64(rng.Intn(3))
		must(q.Enqueue(ctx, []domain.Gap{{From: mid, To: mid, Reason: "island"}}))
		declare(mid, mid)
		check()
		oldFrom := uint64(rng.Intn(int(tail)))
		must(q.Enqueue(ctx, []domain.Gap{
			{From: tail, To: end, Reason: "surround"},
			{From: oldFrom, To: oldFrom + uint64(rng.Intn(int(tail-oldFrom)))},
			{From: end, To: end + 1},     // overlap
			{From: end + 2, To: end + 2}, // adjacent
			{From: mid, To: mid},         // duplicate
		}))
		declare(tail, end+2)
		check()
		if !slices.ContainsFunc(state.Jobs, func(j HistoryJob) bool { return j.To == mid-1 && j.From <= tail }) ||
			!slices.ContainsFunc(state.Jobs, func(j HistoryJob) bool { return j.From == mid && j.To == end+2 && j.Next == mid }) {
			fail("split or merge lost endpoints around %d in [%d,%d]", mid, tail, end+2)
		}
		tail = end + 3
		counts["enqueue"]++
		counts["split"]++
		counts["merge"]++
		counts["dedup"]++
		// A persisted job needs room for the one-past-end cursor.
		for _, from := range []uint64{math.MaxUint64, head} {
			label := "max"
			if from == head {
				label = "throughMax"
			}
			reject(label, errors.New("HISTORY_GAP"), func() error {
				return q.Enqueue(ctx, []domain.Gap{{From: tail, To: tail}, {From: from, To: math.MaxUint64}})
			})
		}
	}
	must(q.Enqueue(ctx, []domain.Gap{{From: head - 2, To: head - 1, Reason: HistoryBaselineFactsGap}}))
	declare(head-2, head-1)
	check()
	for step = 0; step < 210; step++ {
		if active.Token == "" {
			now = now.Add(time.Minute)
			claim()
		}
		c := active
		action := rng.Intn(100)
		if action < 19 {
			enqueue()
			continue
		}
		active = HistoryClaim{}
		switch {
		case action < 39:
			must(q.Complete(ctx, c, historyBatch(c.Height), nil))
			record(c.Height)
			check()
			facts(c.Height)
			reject("duplicate", ErrHistoryClaim, func() error { return q.Complete(ctx, c, historyBatch(c.Height), nil) })
			counts["complete"]++
		case action < 59:
			retry(c, false)
		case action < 79:
			retry(c, true)
		case action < 85:
			reopen(c, false)
			counts["restart"]++
		case action < 93:
			committed := rng.Intn(2) == 0
			injected := errors.New("uncertain history commit")
			s.commitFault = func(b *pebble.Batch) error {
				if committed {
					if err := b.Commit(pebble.Sync); err != nil {
						return err
					}
				}
				return injected
			}
			err := q.Complete(ctx, c, historyBatch(c.Height), nil)
			if !errors.Is(err, injected) || !s.NeedsReopen() {
				fail("unexpected commit outcome: %v", err)
			}
			// commitOwnerBatch fences the entire handle on uncertainty.
			ready = false
			checkOnline()
			if committed {
				record(c.Height)
			}
			reopen(c, committed)
			counts["commitFailure"]++
			if committed {
				counts["afterCommit"]++
			} else {
				counts["beforeCommit"]++
			}
		default:
			// Change only the online generation and journal sequence.
			// The canonical revision, dataset, scope and anchor stay put.
			baseline.Reference.OnlineGeneration++
			baseline.Reference.JournalSeq++
			must(s.InstallBaseline(baseline))
			ready = true
			check()
			stale(c, "generation", ErrHistoryRevision)
			facts(c.Height)
			counts["generation"]++
		}
	}
	for height := range done {
		facts(height)
	}
	return counts
}
