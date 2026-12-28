package analysis

import (
	"encoding/json"
	"fmt"
	"math/big"
	"math/rand"
	"reflect"
	"sort"
	"strings"
	"testing"

	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/journal"
)

func analysisStateBytes(t *testing.T, s *JournalState) []byte {
	t.Helper()
	b, err := json.Marshal(s)
	if err != nil {
		t.Fatal(err)
	}
	return b
}

func analysisCloneSnapshot(t *testing.T, s domain.Snapshot) domain.Snapshot {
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

func analysisNext(previous domain.Snapshot, salt uint64) domain.Snapshot {
	next := previous
	next.Reference.JournalSeq++
	next.Reference.Block.Number++
	next.Reference.Block.ParentHash = previous.Reference.Block.Hash
	next.Reference.Block.Hash = fmt.Sprintf("0x%064x", salt)
	next.Reference.Block.TimestampMS += 60000
	return next
}

func analysisFacts(s domain.Snapshot, amount string) *domain.FactBatch {
	first := swap(s, amount).Swaps[0]
	second := first
	second.LogIndex = 1
	second.EventID = domain.SwapEventID(s.Reference.Block, second.TxIndex, second.LogIndex)
	second.Amount1Out = domain.Amount(amount + "1")
	return &domain.FactBatch{SchemaVersion: 1, DecoderVersion: "uniswap-v2/1", Blocks: []domain.FactBlock{{Block: s.Reference.Block, Swaps: []domain.SwapFact{first, second}}}}
}

func analysisUnit(s domain.Snapshot, amount string) journal.Unit {
	return journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: s, NormalizedFacts: analysisFacts(s, amount)}
}

// Expected mutation matrix. A changed block reference reaches the earlier
// cursor-regression guard after facts are rebuilt for that reference. Same-
// reference facts, pool state, or cursor changes reach
// ANALYTICS_DUPLICATE_CONFLICT, except facts order which reaches the earlier
// FACT_EVENT_SEQUENCE validator. Pool add/remove changes the scope and reaches
// ANALYTICS_CURSOR_REGRESSION. Pool order is content-significant in the unit
// hash, while TestAnalysisNormalizedPoolOrderIsAnExactReplay verifies that a
// normalized order equal to the canonical order is accepted. Exact replay is
// the only other accepted duplicate.
func TestAnalysisContentConflictMutationMatrix(t *testing.T) {
	rng := rand.New(rand.NewSource(0x51a7))
	type mutation struct {
		name     string
		mutate   func(*domain.Snapshot, *domain.FactBatch, *rand.Rand, *journal.Cursor)
		expected string
	}
	mutations := []mutation{
		{"facts_amount", func(_ *domain.Snapshot, f *domain.FactBatch, r *rand.Rand, _ *journal.Cursor) {
			f.Blocks[0].Swaps[0].Amount1Out = domain.Amount(fmt.Sprint(1000000 + r.Intn(900)))
		}, "ANALYTICS_DUPLICATE_CONFLICT"},
		{"facts_direction", func(_ *domain.Snapshot, f *domain.FactBatch, _ *rand.Rand, _ *journal.Cursor) {
			s := &f.Blocks[0].Swaps[0]
			s.Amount0In, s.Amount1Out, s.Amount1In, s.Amount0Out = "0", "0", "1", "1"
		}, "ANALYTICS_DUPLICATE_CONFLICT"},
		{"facts_pool", func(s *domain.Snapshot, f *domain.FactBatch, _ *rand.Rand, _ *journal.Cursor) {
			if len(s.Pools) > 1 {
				f.Blocks[0].Swaps[0].PoolID = s.Pools[1].PoolID
				f.Blocks[0].Swaps[0].Token0 = s.Pools[1].Token0
				f.Blocks[0].Swaps[0].Token1 = s.Pools[1].Token1
			}
		}, "ANALYTICS_DUPLICATE_CONFLICT"},
		{"facts_order", func(_ *domain.Snapshot, f *domain.FactBatch, _ *rand.Rand, _ *journal.Cursor) {
			f.Blocks[0].Swaps[0], f.Blocks[0].Swaps[1] = f.Blocks[0].Swaps[1], f.Blocks[0].Swaps[0]
		}, "FACT_EVENT_SEQUENCE"},
		{"pool_reserve", func(s *domain.Snapshot, _ *domain.FactBatch, r *rand.Rand, _ *journal.Cursor) {
			s.Pools[0].Reserve0 = domain.Amount(fmt.Sprint(r.Intn(9000) + 2))
		}, "ANALYTICS_DUPLICATE_CONFLICT"},
		{"pool_add", func(s *domain.Snapshot, _ *domain.FactBatch, r *rand.Rand, _ *journal.Cursor) {
			p := s.Pools[0]
			p.PoolID = "0x" + strings.Repeat("b", 39) + fmt.Sprintf("%x", r.Intn(15)+1)
			s.Pools = append(s.Pools, p)
			s.Reference.ScopeHash, _ = domain.ScopeHash(s.Pools)
		}, "ANALYTICS_CURSOR_REGRESSION"},
		{"pool_remove", func(s *domain.Snapshot, _ *domain.FactBatch, _ *rand.Rand, _ *journal.Cursor) {
			s.Pools = append([]domain.Pool(nil), s.Pools[:len(s.Pools)-1]...)
			s.Reference.ScopeHash, _ = domain.ScopeHash(s.Pools)
		}, "ANALYTICS_CURSOR_REGRESSION"},
		{"pool_order", func(s *domain.Snapshot, _ *domain.FactBatch, _ *rand.Rand, _ *journal.Cursor) {
			s.Pools[0], s.Pools[1] = s.Pools[1], s.Pools[0]
		}, "ANALYTICS_DUPLICATE_CONFLICT"},
		{"cursor", func(_ *domain.Snapshot, _ *domain.FactBatch, _ *rand.Rand, c *journal.Cursor) { c.Offset++ }, "ANALYTICS_DUPLICATE_CONFLICT"},
	}
	for _, tc := range mutations {
		t.Run(tc.name, func(t *testing.T) {
			base := snapshot(t)
			state := NewJournalState("evm:31337", "chain-parser-go", 1, 60000)
			applyUnit(t, state, journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: base})
			for i := 0; i < 100; i++ {
				next := analysisNext(base, uint64(i+1))
				unit := analysisUnit(next, fmt.Sprint(100+i))
				cursor := journal.Cursor{Topic: "test", Offset: int64(next.Reference.JournalSeq * 4)}
				applyUnit(t, state, unit)
				exact := state.Release()
				for replay := 0; replay < 1+i%3; replay++ {
					if err := state.Apply(unit, cursor); err != nil {
						t.Fatal(err)
					}
					if !reflect.DeepEqual(exact, state.Release()) {
						t.Fatal("exact replay changed candle")
					}
				}
				before := analysisStateBytes(t, state)
				candidate := analysisUnit(analysisCloneSnapshot(t, next), fmt.Sprint(100+i))
				badCursor := cursor
				tc.mutate(&candidate.Snapshot, candidate.NormalizedFacts, rng, &badCursor)
				if tc.name == "cursor" {
					if err := state.Apply(candidate, badCursor); err == nil || err.Error() != tc.expected {
						t.Fatalf("want %s, got %v", tc.expected, err)
					}
				} else {
					if err := state.Apply(candidate, cursor); err == nil || err.Error() != tc.expected {
						t.Fatalf("want %s, got %v", tc.expected, err)
					}
				}
				if after := analysisStateBytes(t, state); !reflect.DeepEqual(before, after) {
					t.Fatal("conflict changed state")
				}
				base = next
				following := analysisNext(base, uint64(i+1000))
				applyUnit(t, state, analysisUnit(following, fmt.Sprint(200+i)))
				base = following
			}
		})
	}
}

func TestAnalysisReferenceMutationsUseEarlierError(t *testing.T) {
	mutations := []struct {
		name   string
		mutate func(*domain.BlockRef)
	}{
		{"block_hash", func(b *domain.BlockRef) { b.Hash = "0x" + fmt.Sprintf("%064x", 11) }},
		{"parent_hash", func(b *domain.BlockRef) { b.ParentHash = "0x" + fmt.Sprintf("%064x", 12) }},
		{"timestamp", func(b *domain.BlockRef) { b.TimestampMS++ }},
	}
	for _, tc := range mutations {
		t.Run(tc.name, func(t *testing.T) {
			for i := 0; i < 100; i++ {
				base := snapshot(t)
				state := NewJournalState("evm:31337", "chain-parser-go", 1, 60000)
				applyUnit(t, state, journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: base})
				next := analysisNext(base, uint64(i+1))
				unit := analysisUnit(next, "100")
				applyUnit(t, state, unit)
				bad := analysisUnit(analysisCloneSnapshot(t, next), "100")
				tc.mutate(&bad.Snapshot.Reference.Block)
				bad.NormalizedFacts.Blocks[0].Block = bad.Snapshot.Reference.Block
				for j := range bad.NormalizedFacts.Blocks[0].Swaps {
					bad.NormalizedFacts.Blocks[0].Swaps[j].EventID = domain.SwapEventID(bad.Snapshot.Reference.Block, bad.NormalizedFacts.Blocks[0].Swaps[j].TxIndex, bad.NormalizedFacts.Blocks[0].Swaps[j].LogIndex)
				}
				if bad.Snapshot.Reference == next.Reference {
					bad.Snapshot.Reference.Block.Hash = "0x" + strings.Repeat("f", 64)
					bad.NormalizedFacts.Blocks[0].Block = bad.Snapshot.Reference.Block
					for j := range bad.NormalizedFacts.Blocks[0].Swaps {
						bad.NormalizedFacts.Blocks[0].Swaps[j].EventID = domain.SwapEventID(bad.Snapshot.Reference.Block, bad.NormalizedFacts.Blocks[0].Swaps[j].TxIndex, bad.NormalizedFacts.Blocks[0].Swaps[j].LogIndex)
					}
				}
				before := analysisStateBytes(t, state)
				err := state.Apply(bad, journal.Cursor{Topic: "test", Offset: int64(next.Reference.JournalSeq * 4)})
				if err == nil || err.Error() != "ANALYTICS_CURSOR_REGRESSION" {
					t.Fatalf("got %v", err)
				}
				if !reflect.DeepEqual(before, analysisStateBytes(t, state)) {
					t.Fatal("reference conflict changed state")
				}
			}
		})
	}
}

func TestAnalysisNormalizedPoolOrderIsAnExactReplay(t *testing.T) {
	for i := 0; i < 100; i++ {
		base := snapshot(t)
		state := NewJournalState("evm:31337", "chain-parser-go", 1, 60000)
		applyUnit(t, state, journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: base})
		next := analysisNext(base, uint64(i+1))
		unit := analysisUnit(next, "100")
		applyUnit(t, state, unit)
		before := state.Release()
		normalized := analysisCloneSnapshot(t, next)
		for left, right := 0, len(normalized.Pools)-1; left < right; left, right = left+1, right-1 {
			normalized.Pools[left], normalized.Pools[right] = normalized.Pools[right], normalized.Pools[left]
		}
		sort.Slice(normalized.Pools, func(a, b int) bool { return normalized.Pools[a].PoolID < normalized.Pools[b].PoolID })
		replay := analysisUnit(normalized, "100")
		if err := state.Apply(replay, journal.Cursor{Topic: "test", Offset: int64(next.Reference.JournalSeq * 4)}); err != nil {
			t.Fatalf("normalized replay %d: %v", i, err)
		}
		if !reflect.DeepEqual(before, state.Release()) {
			t.Fatalf("normalized pool order changed result at %d", i)
		}
	}
}

func TestAnalysisEventContentConflictAndAnalyzerEventIDConflict(t *testing.T) {
	for i := 0; i < 100; i++ {
		base := snapshot(t)
		state := NewJournalState("evm:31337", "chain-parser-go", 1, 60000)
		applyUnit(t, state, journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: base})
		next := analysisNext(base, uint64(i+1))
		fact := swap(next, "100").Swaps[0]
		applyUnit(t, state, journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: next, NormalizedFacts: &domain.FactBatch{SchemaVersion: 1, DecoderVersion: "uniswap-v2/1", Blocks: []domain.FactBlock{{Block: next.Reference.Block, Swaps: []domain.SwapFact{fact}}}}})
		before := analysisStateBytes(t, state)
		changed := fact
		changed.Amount1Out = "101"
		if err := state.addBlocks([]domain.FactBlock{{Block: next.Reference.Block, Swaps: []domain.SwapFact{changed}}}); err == nil || err.Error() != "ANALYTICS_EVENT_CONTENT_CONFLICT" {
			t.Fatalf("got %v", err)
		}
		if !reflect.DeepEqual(before, analysisStateBytes(t, state)) {
			t.Fatal("event content conflict changed state")
		}

		a := New(60000)
		trade := Trade{ID: fact.EventID, Chain: "evm:31337", Pool: fact.PoolID, Block: next.Reference.Block.Hash, TimestampMS: next.Reference.Block.TimestampMS, Base: "1", Quote: "100"}
		if err := a.Apply(trade); err != nil {
			t.Fatal(err)
		}
		beforeCandles := a.Candles()
		trade.Quote = "101"
		if err := a.Apply(trade); err == nil || err.Error() != "EVENT_ID_CONFLICT" {
			t.Fatalf("got %v", err)
		}
		if !reflect.DeepEqual(beforeCandles, a.Candles()) {
			t.Fatal("event ID conflict changed candles")
		}
	}
}

func TestAnalysisConflictSaveLoadPreservesStateAndNextCommit(t *testing.T) {
	for i := 0; i < 100; i++ {
		base := snapshot(t)
		state := NewJournalState("evm:31337", "chain-parser-go", 1, 60000)
		applyUnit(t, state, journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: base})
		next := analysisNext(base, uint64(i+1))
		unit := analysisUnit(next, "100")
		applyUnit(t, state, unit)
		bad := analysisUnit(analysisCloneSnapshot(t, next), "100")
		bad.NormalizedFacts.Blocks[0].Swaps[0].Amount1Out = "1000001"
		before := analysisStateBytes(t, state)
		if err := state.Apply(bad, journal.Cursor{Topic: "test", Offset: int64(next.Reference.JournalSeq * 4)}); err == nil || err.Error() != "ANALYTICS_DUPLICATE_CONFLICT" {
			t.Fatalf("conflict %d: %v", i, err)
		}
		if !reflect.DeepEqual(before, analysisStateBytes(t, state)) {
			t.Fatalf("conflict %d changed state", i)
		}
		path := t.TempDir() + "/analysis.json"
		if err := state.Save(path, 1<<20); err != nil {
			t.Fatal(err)
		}
		reopened, err := LoadJournalState(path, 1<<20, "evm:31337", "chain-parser-go", 1, 60000)
		if err != nil {
			t.Fatal(err)
		}
		if !reflect.DeepEqual(state.Release(), reopened.Release()) || !reflect.DeepEqual(state.Cursor, reopened.Cursor) {
			t.Fatalf("reopen changed state %d", i)
		}
		following := analysisNext(next, uint64(i+1000))
		if err = reopened.Apply(analysisUnit(following, "101"), journal.Cursor{Topic: "test", Offset: int64(following.Reference.JournalSeq * 4)}); err != nil {
			t.Fatalf("next commit after reopen %d: %v", i, err)
		}
	}
}

type independentTrade struct {
	chain, pool, block string
	timestamp, tx, log uint64
	base, quote        string
	id                 string
}

func independentCandles(trades map[string]independentTrade, revisions map[string]uint64, windows map[string]Candle) []Candle {
	groups := map[string][]independentTrade{}
	for _, tr := range trades {
		key := windowKey(tr.chain, tr.pool, tr.timestamp/60000*60000)
		groups[key] = append(groups[key], tr)
	}
	out := make([]Candle, 0, len(groups))
	active := map[string]bool{}
	for key, events := range groups {
		sort.Slice(events, func(i, j int) bool {
			if events[i].timestamp != events[j].timestamp {
				return events[i].timestamp < events[j].timestamp
			}
			if events[i].tx != events[j].tx {
				return events[i].tx < events[j].tx
			}
			if events[i].log != events[j].log {
				return events[i].log < events[j].log
			}
			return events[i].id < events[j].id
		})
		base, quote := new(big.Int), new(big.Int)
		var high, low *big.Rat
		open, close := "", ""
		for i, tr := range events {
			b, _ := new(big.Int).SetString(tr.base, 10)
			q, _ := new(big.Int).SetString(tr.quote, 10)
			p := new(big.Rat).SetFrac(q, b)
			if i == 0 {
				open = p.RatString()
			}
			close = p.RatString()
			if high == nil || p.Cmp(high) > 0 {
				high = new(big.Rat).Set(p)
			}
			if low == nil || p.Cmp(low) < 0 {
				low = new(big.Rat).Set(p)
			}
			base.Add(base, b)
			quote.Add(quote, q)
		}
		parts := stringsSplitWindow(key)
		c := Candle{Chain: parts[0], Pool: parts[1], WindowMS: parseUint(parts[2]), Open: open, Close: close, High: high.RatString(), Low: low.RatString(), BaseVolume: base.String(), QuoteVolume: quote.String(), Count: uint64(len(events)), Revision: revisions[key]}
		out = append(out, c)
		active[key] = true
	}
	for key, c := range windows {
		if !active[key] {
			c.Deleted = true
			c.Revision = revisions[key]
			out = append(out, c)
		}
	}
	sort.Slice(out, func(i, j int) bool {
		if out[i].WindowMS != out[j].WindowMS {
			return out[i].WindowMS < out[j].WindowMS
		}
		return out[i].Pool < out[j].Pool
	})
	return out
}

func stringsSplitWindow(s string) []string {
	var out []string
	for len(s) > 0 {
		i := -1
		for j, c := range s {
			if c == '/' {
				i = j
				break
			}
		}
		if i < 0 {
			out = append(out, s)
			break
		}
		out = append(out, s[:i])
		s = s[i+1:]
	}
	return out
}
func parseUint(s string) uint64 {
	var n uint64
	for _, c := range s {
		n = n*10 + uint64(c-'0')
	}
	return n
}

func TestAnalysisReorgIndependentWindowRecompute(t *testing.T) {
	rng := rand.New(rand.NewSource(0x72656f7267))
	for group := 0; group < 100; group++ {
		base := snapshot(t)
		state := NewJournalState("evm:31337", "chain-parser-go", 1, 60000)
		applyUnit(t, state, journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: base})
		trades := map[string]independentTrade{}
		revisions := map[string]uint64{}
		windows := map[string]Candle{}
		oldBlocks := []domain.BlockRef{}
		oldFacts := []domain.FactBlock{}
		depth := group%5 + 1
		tip := base
		for i := 0; i < depth; i++ {
			tip = analysisNext(tip, uint64(group*20+i+1))
			tip.Reference.Block.TimestampMS = base.Reference.Block.TimestampMS + uint64((i+1)*60000)
			f := swap(tip, fmt.Sprint(100+rng.Intn(50)))
			fact := f.Swaps[0]
			unit := journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: tip, NormalizedFacts: &domain.FactBatch{SchemaVersion: 1, DecoderVersion: "uniswap-v2/1", Blocks: []domain.FactBlock{f}}}
			applyUnit(t, state, unit)
			oldBlocks = append(oldBlocks, tip.Reference.Block)
			oldFacts = append(oldFacts, f)
			tr := independentTrade{"evm:31337", fact.PoolID, tip.Reference.Block.Hash, tip.Reference.Block.TimestampMS, fact.TxIndex, fact.LogIndex, string(fact.Amount0In), string(fact.Amount1Out), fact.EventID}
			trades[tr.id] = tr
			key := windowKey(tr.chain, tr.pool, tr.timestamp/60000*60000)
			revisions[key]++
			windows[key] = Candle{Chain: tr.chain, Pool: tr.pool, WindowMS: tr.timestamp / 60000 * 60000}
		}
		begin := tip
		begin.Reference.JournalSeq++
		begin.Reference.CanonicalEpoch++
		applyUnit(t, state, journal.Unit{Kind: "REORG_BEGIN", Snapshot: begin})
		newTip := base
		newFacts := []domain.FactBlock{}
		newBlocks := []domain.BlockRef{}
		for i := 0; i < depth; i++ {
			newTip = analysisNext(newTip, uint64(group*20+100+i))
			newTip.Reference.Block.TimestampMS = base.Reference.Block.TimestampMS + uint64((i+1)*60000)
			f := swap(newTip, fmt.Sprint(200+rng.Intn(50)))
			if i == depth-1 && group%2 == 0 {
				f.Swaps = nil
			}
			newFacts = append(newFacts, f)
			newBlocks = append(newBlocks, newTip.Reference.Block)
		}
		reverted := append([]domain.BlockRef(nil), oldBlocks...)
		for i, j := 0, len(reverted)-1; i < j; i, j = i+1, j-1 {
			reverted[i], reverted[j] = reverted[j], reverted[i]
		}
		commit := newTip
		commit.Reference.JournalSeq = begin.Reference.JournalSeq + 1
		commit.Reference.CanonicalEpoch = begin.Reference.CanonicalEpoch
		applyUnit(t, state, journal.Unit{Kind: "REORG_COMMIT", Snapshot: commit, NormalizedFacts: &domain.FactBatch{SchemaVersion: 1, DecoderVersion: "uniswap-v2/1", Blocks: newFacts, RevertedBlocks: reverted}})
		for _, f := range oldFacts {
			for _, sf := range f.Swaps {
				delete(trades, sf.EventID)
				key := windowKey("evm:31337", sf.PoolID, f.Block.TimestampMS/60000*60000)
				revisions[key]++
			}
		}
		for _, f := range newFacts {
			for _, sf := range f.Swaps {
				tr := independentTrade{"evm:31337", sf.PoolID, f.Block.Hash, f.Block.TimestampMS, sf.TxIndex, sf.LogIndex, string(sf.Amount0In), string(sf.Amount1Out), sf.EventID}
				trades[tr.id] = tr
				key := windowKey(tr.chain, tr.pool, tr.timestamp/60000*60000)
				revisions[key]++
				windows[key] = Candle{Chain: tr.chain, Pool: tr.pool, WindowMS: tr.timestamp / 60000 * 60000}
			}
		}
		want := independentCandles(trades, revisions, windows)
		got := state.Release().Candles
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("group %d depth %d independent reorg mismatch\n got=%+v\nwant=%+v", group, depth, got, want)
		}

		// A second canonical transition returns to the original branch. This
		// catches implementations that add the replacement branch but fail to
		// revoke it when the original block becomes canonical again.
		roundBegin := commit
		roundBegin.Reference.JournalSeq++
		roundBegin.Reference.CanonicalEpoch++
		applyUnit(t, state, journal.Unit{Kind: "REORG_BEGIN", Snapshot: roundBegin})
		roundReverted := append([]domain.BlockRef(nil), newBlocks...)
		for i, j := 0, len(roundReverted)-1; i < j; i, j = i+1, j-1 {
			roundReverted[i], roundReverted[j] = roundReverted[j], roundReverted[i]
		}
		roundCommit := tip
		roundCommit.Reference.JournalSeq = roundBegin.Reference.JournalSeq + 1
		roundCommit.Reference.CanonicalEpoch = roundBegin.Reference.CanonicalEpoch
		applyUnit(t, state, journal.Unit{Kind: "REORG_COMMIT", Snapshot: roundCommit, NormalizedFacts: &domain.FactBatch{
			SchemaVersion: 1, DecoderVersion: "uniswap-v2/1", Blocks: oldFacts, RevertedBlocks: roundReverted,
		}})
		for _, f := range newFacts {
			for _, sf := range f.Swaps {
				delete(trades, sf.EventID)
				key := windowKey("evm:31337", sf.PoolID, f.Block.TimestampMS/60000*60000)
				revisions[key]++
			}
		}
		for _, f := range oldFacts {
			for _, sf := range f.Swaps {
				tr := independentTrade{"evm:31337", sf.PoolID, f.Block.Hash, f.Block.TimestampMS, sf.TxIndex, sf.LogIndex, string(sf.Amount0In), string(sf.Amount1Out), sf.EventID}
				trades[tr.id] = tr
				key := windowKey(tr.chain, tr.pool, tr.timestamp/60000*60000)
				revisions[key]++
				windows[key] = Candle{Chain: tr.chain, Pool: tr.pool, WindowMS: tr.timestamp / 60000 * 60000}
			}
		}
		want = independentCandles(trades, revisions, windows)
		got = state.Release().Candles
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("group %d depth %d round-trip mismatch\n got=%+v\nwant=%+v", group, depth, got, want)
		}
	}
}
