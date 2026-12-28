package reducer

import (
	"encoding/json"
	"fmt"
	"math/rand"
	"reflect"
	"strings"
	"testing"

	"xone/chain-parser-go/internal/domain"
)

func canonicalReducerSnapshot(t *testing.T, s domain.Snapshot) domain.Snapshot {
	t.Helper()
	raw, err := json.Marshal(s)
	if err != nil {
		t.Fatal(err)
	}
	var out domain.Snapshot
	if err = json.Unmarshal(raw, &out); err != nil {
		t.Fatal(err)
	}
	return out
}

func persistedReducerSnapshot(t *testing.T, store *Store) domain.Snapshot {
	t.Helper()
	raw, closer, err := store.db.Get([]byte("online/current"))
	if err != nil {
		t.Fatal(err)
	}
	defer closer.Close()
	var out domain.Snapshot
	if err = json.Unmarshal(raw, &out); err != nil {
		t.Fatal(err)
	}
	return out
}

func reducerV3Snapshot(s domain.Snapshot) domain.Snapshot {
	p := s.Pools[0]
	p.Protocol = "uniswap-v3"
	p.Reserve0, p.Reserve1 = "0", "0"
	p.FeeNumerator, p.FeeDenominator = 3000, 1000000
	p.AdapterVersion = "uniswap-v3/core-1"
	p.V3 = &domain.V3State{
		SqrtPriceX96: "79228162514264337593543950336", Tick: 0, Liquidity: "1000000", TickSpacing: 60,
		Factory: "0x" + strings.Repeat("1", 40), CodeSHA256: strings.Repeat("a", 64), MaxSteps: 512,
		TickWords: []domain.V3BitmapWord{{WordPos: -1, Bitmap: "0"}, {WordPos: 0, Bitmap: "0"}},
	}
	s.Pools[0] = p
	s.Reference.ScopeHash, _ = domain.ScopeHash(s.Pools)
	return s
}

// Each mutator changes one representation field. The commit sequence and all
// other fields remain equal, so a successful Commit would be a silent overwrite.
func conflictSnapshot(previous domain.Snapshot, salt uint64) domain.Snapshot {
	next := clone(previous)
	next.Reference.JournalSeq++
	next.Reference.Block.Number++
	next.Reference.Block.ParentHash = previous.Reference.Block.Hash
	next.Reference.Block.Hash = fmt.Sprintf("0x%064x", salt)
	next.Reference.Block.TimestampMS++
	return next
}

// Mutation expectations are determined by validation order. Block and pool
// content changes with the same JournalSeq reach DUPLICATE_CONTENT_CONFLICT.
// A V3 tick change reaches V3_PRICE_TICK_MISMATCH first because the synthetic
// fixture's sqrt price encodes tick zero. Pool order remains content-significant
// in domain.Hash even though ScopeHash normalizes pool IDs. Exact replay is the
// only same-sequence input accepted by Store.Commit.
func TestReducerContentConflictMutationsRemainDurableAndRecoverable(t *testing.T) {
	t.Parallel()
	rng := rand.New(rand.NewSource(0x5eedc0de))
	type mutation struct {
		name     string
		prepare  func(domain.Snapshot) domain.Snapshot
		mutate   func(*domain.Snapshot, *rand.Rand)
		expected string
	}
	mutations := []mutation{
		{name: "block_hash", expected: "DUPLICATE_CONTENT_CONFLICT", mutate: func(s *domain.Snapshot, r *rand.Rand) {
			s.Reference.Block.Hash = fmt.Sprintf("0x%064x", r.Uint64())
		}},
		{name: "parent_hash", expected: "DUPLICATE_CONTENT_CONFLICT", mutate: func(s *domain.Snapshot, r *rand.Rand) {
			s.Reference.Block.ParentHash = fmt.Sprintf("0x%064x", r.Uint64())
		}},
		{name: "timestamp", expected: "DUPLICATE_CONTENT_CONFLICT", mutate: func(s *domain.Snapshot, r *rand.Rand) {
			s.Reference.Block.TimestampMS += uint64(r.Intn(1000) + 1)
		}},
		{name: "pool_reserve", expected: "DUPLICATE_CONTENT_CONFLICT", mutate: func(s *domain.Snapshot, r *rand.Rand) {
			if len(s.Pools) == 0 {
				t.Fatal("fixture has no pools")
			}
			s.Pools[0].Reserve0 = domain.Amount(fmt.Sprint(r.Uint64() + 1))
		}},
		{name: "pool_add", expected: "DUPLICATE_CONTENT_CONFLICT", mutate: func(s *domain.Snapshot, r *rand.Rand) {
			if len(s.Pools) == 0 {
				t.Fatal("fixture has no pools")
			}
			p := s.Pools[0]
			p.PoolID = "0x" + strings.Repeat("a", 39) + fmt.Sprintf("%x", r.Intn(15)+1)
			s.Pools = append(s.Pools, p)
			s.Reference.ScopeHash, _ = domain.ScopeHash(s.Pools)
		}},
		{name: "pool_remove", expected: "DUPLICATE_CONTENT_CONFLICT", mutate: func(s *domain.Snapshot, _ *rand.Rand) {
			if len(s.Pools) < 2 {
				return
			}
			s.Pools = append([]domain.Pool(nil), s.Pools[:len(s.Pools)-1]...)
			s.Reference.ScopeHash, _ = domain.ScopeHash(s.Pools)
		}},
		{name: "pool_order", expected: "DUPLICATE_CONTENT_CONFLICT", mutate: func(s *domain.Snapshot, _ *rand.Rand) {
			if len(s.Pools) >= 2 {
				s.Pools[0], s.Pools[1] = s.Pools[1], s.Pools[0]
			}
		}},
		{name: "pool_price", prepare: reducerV3Snapshot, expected: "DUPLICATE_CONTENT_CONFLICT", mutate: func(s *domain.Snapshot, _ *rand.Rand) {
			s.Pools[0].V3.SqrtPriceX96 = "79228162514264337593543950337"
		}},
		{name: "pool_tick", prepare: reducerV3Snapshot, expected: "V3_PRICE_TICK_MISMATCH", mutate: func(s *domain.Snapshot, _ *rand.Rand) {
			s.Pools[0].V3.Tick = 1
		}},
	}

	for _, tc := range mutations {
		t.Run(tc.name, func(t *testing.T) {
			base := baseline(t)
			if tc.prepare != nil {
				base = tc.prepare(base)
			}
			path := t.TempDir()
			store, err := Open(path, "chain-parser-go", 1, 128)
			if err != nil {
				t.Fatal(err)
			}
			if err = store.InstallBaseline(base); err != nil {
				store.Close()
				t.Fatal(err)
			}
			for i := 0; i < 100; i++ {
				valid := conflictSnapshot(base, uint64(i+1))
				if err = store.Commit(valid); err != nil {
					store.Close()
					t.Fatalf("valid commit %d: %v", i, err)
				}
				beforeCurrent, ok := store.Current()
				if !ok {
					store.Close()
					t.Fatal("current snapshot missing")
				}
				beforeRecords, err := store.Records(0, 100)
				if err != nil {
					store.Close()
					t.Fatal(err)
				}
				conflict := clone(valid)
				tc.mutate(&conflict, rng)
				if reflect.DeepEqual(conflict, valid) {
					t.Fatal("mutator made no change")
				}
				if err = store.Commit(conflict); err == nil || err.Error() != tc.expected {
					store.Close()
					t.Fatalf("mutation %d accepted or wrong error: %v", i, err)
				}
				afterCurrent, ok := store.Current()
				if !ok || !reflect.DeepEqual(canonicalReducerSnapshot(t, beforeCurrent), canonicalReducerSnapshot(t, afterCurrent)) {
					store.Close()
					t.Fatalf("conflict changed current snapshot at %d", i)
				}
				afterRecords, err := store.Records(0, 100)
				if err != nil || !reflect.DeepEqual(beforeRecords, afterRecords) {
					store.Close()
					t.Fatalf("conflict changed journal at %d: %v", i, err)
				}

				base = valid
			}
			finalCurrent, ok := store.Current()
			if !ok {
				store.Close()
				t.Fatal("final current snapshot missing")
			}
			finalRecords, err := store.Records(0, 1000)
			if err != nil {
				store.Close()
				t.Fatal(err)
			}
			if err = store.Close(); err != nil {
				t.Fatal(err)
			}
			store, err = Open(path, "chain-parser-go", 1, 128)
			if err != nil {
				t.Fatal(err)
			}
			if !reflect.DeepEqual(canonicalReducerSnapshot(t, finalCurrent), canonicalReducerSnapshot(t, persistedReducerSnapshot(t, store))) {
				store.Close()
				t.Fatal("reopen changed persisted current snapshot")
			}
			reopenedRecords, err := store.Records(0, 1000)
			if err != nil || !reflect.DeepEqual(finalRecords, reopenedRecords) {
				store.Close()
				t.Fatalf("reopen changed journal: %v", err)
			}
			recovered := clone(finalCurrent)
			recovered.Reference.OnlineGeneration++
			recovered.Reference.JournalSeq++
			if err = store.InstallBaseline(recovered); err != nil {
				store.Close()
				t.Fatalf("reopen baseline: %v", err)
			}
			if err = store.Commit(conflictSnapshot(recovered, 10001)); err != nil {
				store.Close()
				t.Fatalf("next commit after reopen: %v", err)
			}
			if err = store.Close(); err != nil {
				t.Fatal(err)
			}
		})
	}
}

func TestReducerExactReplayKeepsCurrentAndJournal(t *testing.T) {
	rng := rand.New(rand.NewSource(0xdecafbad))
	for i := 0; i < 100; i++ {
		path := t.TempDir()
		store, err := Open(path, "chain-parser-go", 1, 128)
		if err != nil {
			t.Fatal(err)
		}
		base := baseline(t)
		if err = store.InstallBaseline(base); err != nil {
			store.Close()
			t.Fatal(err)
		}
		next := conflictSnapshot(base, rng.Uint64())
		if err = store.Commit(next); err != nil {
			store.Close()
			t.Fatal(err)
		}
		before, ok := store.Current()
		if !ok {
			store.Close()
			t.Fatal("current snapshot missing")
		}
		beforeRecords, err := store.Records(0, 100)
		if err != nil {
			store.Close()
			t.Fatal(err)
		}
		for replay := 0; replay < 1+int(rng.Intn(3)); replay++ {
			if err = store.Commit(next); err != nil {
				store.Close()
				t.Fatalf("exact replay %d: %v", replay, err)
			}
		}
		after, ok := store.Current()
		if !ok || !reflect.DeepEqual(canonicalReducerSnapshot(t, before), canonicalReducerSnapshot(t, after)) {
			store.Close()
			t.Fatal("exact replay changed current snapshot")
		}
		afterRecords, err := store.Records(0, 100)
		if err != nil || !reflect.DeepEqual(beforeRecords, afterRecords) {
			store.Close()
			t.Fatalf("exact replay changed journal: %v", err)
		}
		if err = store.Close(); err != nil {
			t.Fatal(err)
		}
	}
}
