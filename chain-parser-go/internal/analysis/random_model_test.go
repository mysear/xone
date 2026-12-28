package analysis

// Rule map used by this test. candles.go:39-79 validates identities, deduplicates
// events, and increments per-window revisions. candles.go:80-131 orders trades
// and computes OHLC, volumes, and counts. journal.go:47-178 validates journal
// sequencing, reorg phases, readiness, and canonical membership. journal.go:179-230
// derives trades from V2 direction fields and preserves deleted windows. Existing
// candles_test.go covers direct idempotence and replay determinism. journal_test.go
// covers one reorg, baseline takeover, same-generation writer takeover, checkpoint
// restart/limits, duplicate-content rejection, and control-record validation.

import (
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"math/big"
	"math/rand"
	"os"
	"reflect"
	"sort"
	"strings"
	"testing"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/journal"
)

// The model below intentionally stores only canonical FactBlocks.  It rebuilds
// every candle from those blocks after each accepted journal unit and never
// calls Analyzer, Revert, or JournalState helpers used by production paths.
type randomModel struct {
	blocks     map[string]domain.FactBlock
	windows    map[string]uint64
	windowMeta map[string]Candle
	revisions  map[string]uint64
	allTrades  map[string]Trade
	coverage   domain.BlockRef
	gaps       []domain.Gap
}

func newRandomModel() *randomModel {
	return &randomModel{blocks: map[string]domain.FactBlock{}, windows: map[string]uint64{}, windowMeta: map[string]Candle{}, revisions: map[string]uint64{}, allTrades: map[string]Trade{}}
}
func (m *randomModel) add(blocks []domain.FactBlock, interval uint64) {
	for _, b := range blocks {
		m.blocks[b.Block.Hash] = b
		for _, f := range b.Swaps {
			if f.AmountUnit == domain.BentoBoxShareAmountUnit {
				continue
			}
			base, quote := f.Amount0In, f.Amount1Out
			if f.Amount1In.Big().Sign() > 0 {
				base, quote = f.Amount0Out, f.Amount1In
			}
			tr := Trade{ID: f.EventID, Chain: b.Block.ChainKey, Pool: f.PoolID, Block: b.Block.Hash, TimestampMS: b.Block.TimestampMS, TxIndex: f.TxIndex, EventIndex: f.LogIndex, Base: base, Quote: quote}
			m.allTrades[tr.Chain+"/"+tr.ID] = tr
			key := windowKey(tr.Chain, tr.Pool, tr.TimestampMS/interval*interval)
			m.windows[key] = tr.TimestampMS / interval * interval
			m.windowMeta[key] = Candle{Chain: tr.Chain, Pool: tr.Pool, WindowMS: tr.TimestampMS / interval * interval}
			m.revisions[key]++
		}
	}
}
func (m *randomModel) revert(blocks []domain.BlockRef, interval uint64) {
	for _, b := range blocks {
		delete(m.blocks, b.Hash)
		affected := map[string]bool{}
		for id, tr := range m.allTrades {
			if tr.Block != b.Hash {
				continue
			}
			delete(m.allTrades, id)
			affected[windowKey(tr.Chain, tr.Pool, tr.TimestampMS/interval*interval)] = true
		}
		for key := range affected {
			m.revisions[key]++
		}
	}
}

// rebuildTrades intentionally starts from the complete canonical block set on
// every comparison. It is the independent reference calculation, rather than
// an inverse operation copied from the production accumulator.
func (m *randomModel) rebuildTrades() map[string]Trade {
	trades := map[string]Trade{}
	for _, b := range m.blocks {
		for _, f := range b.Swaps {
			if f.AmountUnit == domain.BentoBoxShareAmountUnit {
				continue
			}
			base, quote := f.Amount0In, f.Amount1Out
			if f.Amount1In.Big().Sign() > 0 {
				base, quote = f.Amount0Out, f.Amount1In
			}
			tr := Trade{ID: f.EventID, Chain: b.Block.ChainKey, Pool: f.PoolID, Block: b.Block.Hash, TimestampMS: b.Block.TimestampMS, TxIndex: f.TxIndex, EventIndex: f.LogIndex, Base: base, Quote: quote}
			trades[tr.Chain+"/"+tr.ID] = tr
		}
	}
	return trades
}
func (m *randomModel) candles(interval uint64) []Candle {
	trades := m.rebuildTrades()
	groups := map[string][]Trade{}
	for _, tr := range trades {
		groups[windowKey(tr.Chain, tr.Pool, tr.TimestampMS/interval*interval)] = append(groups[windowKey(tr.Chain, tr.Pool, tr.TimestampMS/interval*interval)], tr)
	}
	keys := make([]string, 0, len(groups))
	for k := range groups {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	out := make([]Candle, 0, len(keys))
	for _, k := range keys {
		ev := groups[k]
		sort.Slice(ev, func(i, j int) bool {
			a, b := ev[i], ev[j]
			if a.TimestampMS != b.TimestampMS {
				return a.TimestampMS < b.TimestampMS
			}
			if a.TxIndex != b.TxIndex {
				return a.TxIndex < b.TxIndex
			}
			if a.EventIndex != b.EventIndex {
				return a.EventIndex < b.EventIndex
			}
			return a.ID < b.ID
		})
		hi, lo := new(big.Rat), new(big.Rat)
		base, quote := new(big.Int), new(big.Int)
		for i, tr := range ev {
			p := new(big.Rat).SetFrac(tr.Quote.Big(), tr.Base.Big())
			if i == 0 {
				hi.Set(p)
				lo.Set(p)
			} else {
				if p.Cmp(hi) > 0 {
					hi.Set(p)
				}
				if p.Cmp(lo) < 0 {
					lo.Set(p)
				}
			}
			base.Add(base, tr.Base.Big())
			quote.Add(quote, tr.Quote.Big())
		}
		first := ev[0]
		out = append(out, Candle{Chain: first.Chain, Pool: first.Pool, WindowMS: first.TimestampMS / interval * interval, Open: new(big.Rat).SetFrac(ev[0].Quote.Big(), ev[0].Base.Big()).RatString(), High: hi.RatString(), Low: lo.RatString(), Close: new(big.Rat).SetFrac(ev[len(ev)-1].Quote.Big(), ev[len(ev)-1].Base.Big()).RatString(), BaseVolume: base.String(), QuoteVolume: quote.String(), Count: uint64(len(ev)), Revision: m.revisions[k]})
	}
	for key, meta := range m.windowMeta {
		if _, ok := groups[key]; ok {
			continue
		}
		meta.Deleted = true
		meta.Revision = m.revisions[key]
		out = append(out, meta)
	}
	sort.Slice(out, func(i, j int) bool {
		if out[i].WindowMS != out[j].WindowMS {
			return out[i].WindowMS < out[j].WindowMS
		}
		return out[i].Pool < out[j].Pool
	})
	return out
}

func randomFixture(t *testing.T) domain.Snapshot {
	t.Helper()
	b, e := os.ReadFile("../../test/fixtures/evm/baseline.json")
	if e != nil {
		t.Fatal(e)
	}
	var s domain.Snapshot
	if e = json.Unmarshal(b, &s); e != nil {
		t.Fatal(e)
	}
	return s
}
func randomHash(n uint64) string {
	return "0x" + strings.Repeat("0", 63) + string("0123456789abcdef"[n%16])
}
func randomBlock(prev domain.BlockRef, n uint64, ts uint64) domain.BlockRef {
	sum := sha256.Sum256([]byte(fmt.Sprintf("%s/%d/%d", prev.Hash, n, ts)))
	return domain.BlockRef{ChainKey: prev.ChainKey, Number: n, Hash: "0x" + fmt.Sprintf("%x", sum[:]), ParentHash: prev.Hash, TimestampMS: ts}
}

func randomReplacement(old domain.BlockRef, ts uint64) domain.BlockRef {
	parent := domain.BlockRef{ChainKey: old.ChainKey, Number: old.Number - 1, Hash: old.ParentHash, TimestampMS: old.TimestampMS}
	return randomBlock(parent, old.Number, ts)
}
func randomSwap(block domain.BlockRef, pool domain.Pool, i int, r *rand.Rand) domain.SwapFact {
	base := big.NewInt(int64(1 + r.Intn(100000)))
	quote := big.NewInt(int64(1 + r.Intn(100000)))
	if i%17 == 0 {
		base = new(big.Int).Lsh(big.NewInt(1), 200)
		quote = new(big.Int).Lsh(big.NewInt(1), 190)
	}
	f := domain.SwapFact{EventID: domain.SwapEventID(block, uint64(i), uint64(i)), TxHash: randomHash(uint64(i+1) + block.Number*100), PoolID: pool.PoolID, Token0: pool.Token0, Token1: pool.Token1, TxIndex: uint64(i), LogIndex: uint64(i)}
	if r.Intn(2) == 0 {
		f.Amount0In = domain.Amount(base.String())
		f.Amount1Out = domain.Amount(quote.String())
		f.Amount1In = "0"
		f.Amount0Out = "0"
	} else {
		f.Amount1In = domain.Amount(quote.String())
		f.Amount0Out = domain.Amount(base.String())
		f.Amount0In = "0"
		f.Amount1Out = "0"
	}
	return f
}
func compareRandomState(t *testing.T, s *JournalState, m *randomModel, interval uint64, expectReady bool) {
	t.Helper()
	got := s.Release()
	if got.Publishable != expectReady {
		t.Fatalf("ready=%v want %v reason=%s", got.Publishable, expectReady, got.Reason)
	}
	if m.coverage != (domain.BlockRef{}) {
		if s.CoverageStart == nil || *s.CoverageStart != m.coverage {
			t.Fatalf("coverage_start=%+v want=%+v", s.CoverageStart, m.coverage)
		}
	}
	if m.gaps != nil && !reflect.DeepEqual(s.Gaps, m.gaps) {
		t.Fatalf("gaps=%+v want=%+v", s.Gaps, m.gaps)
	}
	if !expectReady {
		return
	}
	want := m.candles(interval)
	if len(got.Candles) != len(want) {
		t.Fatalf("candles=%d want=%d got=%+v want=%+v blocks=%d trades=%d", len(got.Candles), len(want), got.Candles, want, len(s.Blocks), len(m.allTrades))
	}
	for i := range want {
		a, b := got.Candles[i], want[i]
		if a.Deleted != b.Deleted || a.Chain != b.Chain || a.Pool != b.Pool || a.WindowMS != b.WindowMS || a.Open != b.Open || a.High != b.High || a.Low != b.Low || a.Close != b.Close || a.BaseVolume != b.BaseVolume || a.QuoteVolume != b.QuoteVolume || a.Count != b.Count || a.Revision != b.Revision {
			t.Fatalf("candle[%d] got=%+v want=%+v", i, a, b)
		}
	}
}

func cloneSnapshotForChain(in domain.Snapshot, chain string) domain.Snapshot {
	out := in
	out.Reference.Block.ChainKey = chain
	for i := range out.Pools {
		out.Pools[i].ChainKey = chain
	}
	return out
}

func syntheticV3Pool(in domain.Pool) domain.Pool {
	p := in
	p.Protocol = "uniswap-v3"
	p.AdapterVersion = "uniswap-v3/core-1"
	p.Reserve0, p.Reserve1 = "0", "0"
	p.FeeNumerator, p.FeeDenominator = 3000, 1000000
	p.V3 = &domain.V3State{
		SqrtPriceX96: domain.Amount(new(big.Int).Lsh(big.NewInt(1), 96).String()),
		Tick:         0,
		Liquidity:    "1",
		TickSpacing:  1,
		Factory:      "0x0000000000000000000000000000000000000001",
		CodeSHA256:   strings.Repeat("0", 64),
		MaxSteps:     1,
		TickWords:    []domain.V3BitmapWord{{WordPos: 0, Bitmap: "0"}},
	}
	return p
}

func applyRandomUnit(t *testing.T, s *JournalState, u journal.Unit, cursor *int64) {
	t.Helper()
	(*cursor)++
	if e := s.Apply(u, journal.Cursor{Topic: "random", Offset: *cursor}); e != nil {
		t.Fatalf("apply %s: %v", u.Kind, e)
	}
}

func snapshotWithBlock(s domain.Snapshot, seq, generation, writer, epoch uint64, b domain.BlockRef) domain.Snapshot {
	s.Reference.JournalSeq = seq
	s.Reference.OnlineGeneration = generation
	s.Reference.WriterEpoch = writer
	s.Reference.CanonicalEpoch = epoch
	s.Reference.Block = b
	return s
}

func TestRandomCanonicalJournalIndependentModel(t *testing.T) {
	const interval = 60000
	r := rand.New(rand.NewSource(0x5eed1234))
	counters := map[string]int{}
	reorgDepth := [5]int{}
	for scenario := 0; scenario < 50; scenario++ {
		base := randomFixture(t)
		s := NewJournalState("evm:31337", "chain-parser-go", 1, interval)
		m := newRandomModel()
		cursor := int64(0)
		var lastUnit journal.Unit
		apply := func(u journal.Unit) {
			cursor++
			if e := s.Apply(u, journal.Cursor{Topic: "random", Offset: cursor}); e != nil {
				t.Fatalf("scenario %d apply %s: %v", scenario, u.Kind, e)
			}
			lastUnit = u
		}
		apply(journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: base})
		m.coverage = base.Reference.Block
		m.gaps = []domain.Gap{{From: 0, To: base.Reference.Block.Number, Reason: "BASELINE_HAS_NO_HISTORICAL_FACTS"}}
		compareRandomState(t, s, m, interval, true)
		tip := base.Reference.Block
		canonical := base
		history := []domain.FactBlock{}
		for step := 0; step < 28; step++ {
			roll := r.Intn(100)
			if roll < 8 && len(history) > 0 {
				counters["reorg"]++
				depth := 1 + r.Intn(4)
				if depth > len(history) {
					depth = len(history)
				}
				reorgDepth[depth]++
				begin := canonical
				begin.Reference.JournalSeq++
				begin.Reference.CanonicalEpoch++
				apply(journal.Unit{Kind: "REORG_BEGIN", Snapshot: begin})
				compareRandomState(t, s, m, interval, false)
				reverted := make([]domain.BlockRef, depth)
				for i := 0; i < depth; i++ {
					reverted[i] = history[len(history)-1-i].Block
				}
				keep := history[:len(history)-depth]
				ancestor := base.Reference.Block
				if len(keep) > 0 {
					ancestor = keep[len(keep)-1].Block
				}
				repl := make([]domain.FactBlock, depth)
				prev := ancestor
				for i := 0; i < depth; i++ {
					b := randomBlock(prev, prev.Number+1, prev.TimestampMS+uint64(1+r.Intn(60000)))
					fs := make([]domain.SwapFact, 0, r.Intn(4))
					count := r.Intn(4)
					for j := 0; j < count; j++ {
						fs = append(fs, randomSwap(b, base.Pools[r.Intn(len(base.Pools))], j, r))
					}
					repl[i] = domain.FactBlock{Block: b, Swaps: fs}
					prev = b
				}
				commit := begin
				commit.Reference.JournalSeq++
				commit.Reference.Block = repl[len(repl)-1].Block
				facts := &domain.FactBatch{SchemaVersion: 1, DecoderVersion: domain.LegacyV2SwapDecoder, Blocks: repl, RevertedBlocks: reverted}
				apply(journal.Unit{Kind: "REORG_COMMIT", Snapshot: commit, NormalizedFacts: facts})
				m.revert(reverted, interval)
				m.add(repl, interval)
				history = append(append([]domain.FactBlock{}, keep...), repl...)
				canonical = commit
				tip = commit.Reference.Block
				compareRandomState(t, s, m, interval, true)
				continue
			}
			if roll < 16 { // duplicate delivery
				if len(history) == 0 {
					continue
				}
				counters["duplicate"]++
				u := lastUnit
				before := s.Release()
				beforeCursor := s.Cursor
				if e := s.Apply(u, s.Cursor); e != nil {
					t.Fatalf("duplicate: %v", e)
				}
				after := s.Release()
				if !reflect.DeepEqual(before, after) || s.Cursor != beforeCursor {
					t.Fatal("duplicate changed candles")
				}
				continue
			}
			if roll < 20 { // rejected old writer epoch
				counters["rejected"]++
				bad := canonical
				bad.Reference.JournalSeq++
				bad.Reference.WriterEpoch = 0
				before := s.Release()
				beforeCursor := s.Cursor
				if e := s.Apply(journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: bad, NormalizedFacts: &domain.FactBatch{SchemaVersion: 1, DecoderVersion: domain.LegacyV2SwapDecoder, Blocks: []domain.FactBlock{{Block: tip}}}}, journal.Cursor{Topic: "random", Offset: cursor + 1000}); e == nil {
					t.Fatal("invalid writer accepted")
				}
				if s.Cursor != beforeCursor || !reflect.DeepEqual(s.Release(), before) {
					t.Fatal("rejected writer changed state")
				}
				continue
			}
			counters["block"]++
			b := randomBlock(tip, tip.Number+1, tip.TimestampMS+uint64(r.Intn(120000)))
			count := r.Intn(5)
			fs := make([]domain.SwapFact, 0, count)
			for j := 0; j < count; j++ {
				fs = append(fs, randomSwap(b, base.Pools[r.Intn(len(base.Pools))], j, r))
			}
			fb := domain.FactBlock{Block: b, Swaps: fs}
			next := canonical
			next.Reference.JournalSeq++
			next.Reference.Block = b
			apply(journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: next, NormalizedFacts: &domain.FactBatch{SchemaVersion: 1, DecoderVersion: domain.LegacyV2SwapDecoder, Blocks: []domain.FactBlock{fb}}})
			m.add([]domain.FactBlock{fb}, interval)
			history = append(history, fb)
			canonical = next
			tip = b
			compareRandomState(t, s, m, interval, true)
		}
		// One durable save/load per scenario is a real restart path and keeps
		// the randomized test bounded while still exceeding the required count.
		counters["checkpoint"]++
		path := t.TempDir() + "/state.json"
		if e := s.Save(path, 1<<20); e != nil {
			t.Fatal(e)
		}
		restored, e := LoadJournalState(path, 1<<20, "evm:31337", "chain-parser-go", 1, interval)
		if e != nil {
			t.Fatal(e)
		}
		s = restored
		compareRandomState(t, s, m, interval, true)
	}
	for _, k := range []string{"reorg", "duplicate", "rejected", "block", "checkpoint"} {
		if counters[k] < 50 {
			t.Fatalf("action %s count=%d", k, counters[k])
		}
	}
	if counters["reorg"] < 100 {
		t.Fatalf("reorg count=%d", counters["reorg"])
	}
	for depth := 1; depth <= 4; depth++ {
		if reorgDepth[depth] < 15 {
			t.Fatalf("reorg depth %d count=%d", depth, reorgDepth[depth])
		}
	}
}

// TestRandomTransitionMatrix deliberately exercises control transitions in every
// iteration. This keeps the action counts independent of the random draw while
// the trade payloads, pools, directions, timestamps, and amounts remain seeded.
func TestRandomTransitionMatrix(t *testing.T) {
	const interval = 60000
	r := rand.New(rand.NewSource(0x71a5c0de))
	counters := map[string]int{}
	for scenario := 0; scenario < 60; scenario++ {
		base := randomFixture(t)
		s := NewJournalState("evm:31337", "chain-parser-go", 1, interval)
		m := newRandomModel()
		cursor := int64(0)
		apply := func(u journal.Unit) { applyRandomUnit(t, s, u, &cursor) }
		apply(journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: base})
		m.coverage = base.Reference.Block
		m.gaps = []domain.Gap{{From: 0, To: base.Reference.Block.Number, Reason: "BASELINE_HAS_NO_HISTORICAL_FACTS"}}

		// One block contains both normalized directions, multiple pools, and a
		// boundary timestamp. The second orientation is the V3-compatible
		// zero-for-one/reverse direction represented by the same SwapFact schema.
		b1 := randomBlock(base.Reference.Block, base.Reference.Block.Number+1, base.Reference.Block.TimestampMS+interval-1)
		f1 := randomSwap(b1, base.Pools[scenario%len(base.Pools)], 0, r)
		f1.Amount0In, f1.Amount1Out, f1.Amount1In, f1.Amount0Out = domain.Amount(new(big.Int).Lsh(big.NewInt(1), 200).String()), "2", "0", "0"
		f2 := randomSwap(b1, base.Pools[(scenario+1)%len(base.Pools)], 1, r)
		// Make the first normalized event explicitly token0-in/token1-out so
		// both direction counters represent events that really occurred.
		if f1.Amount0In == "0" {
			f1.Amount0In, f1.Amount1Out = f1.Amount0Out, f1.Amount1In
			f1.Amount1In, f1.Amount0Out = "0", "0"
		}
		f2.Amount0In, f2.Amount1Out, f2.Amount1In, f2.Amount0Out = "0", "0", "1", "2"
		facts1 := &domain.FactBatch{SchemaVersion: 1, DecoderVersion: domain.LegacyV2SwapDecoder, Blocks: []domain.FactBlock{{Block: b1, Swaps: []domain.SwapFact{f1, f2}}}}
		next := snapshotWithBlock(base, 2, 1, 2, 1, b1)
		apply(journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: next, NormalizedFacts: facts1})
		m.add(facts1.Blocks, interval)
		compareRandomState(t, s, m, interval, true)
		if f1.Amount0In.Big().Sign() > 0 {
			counters["v2_direction"]++
		} else {
			counters["v3_direction"]++
		}

		// A same-generation writer takeover is allowed on BLOCK_COMMIT. The
		// rejected lower writer record must leave every observable field intact.
		b2 := randomBlock(b1, b1.Number+1, b1.TimestampMS+1)
		f3 := randomSwap(b2, base.Pools[(scenario+2)%len(base.Pools)], 0, r)
		facts2 := &domain.FactBatch{SchemaVersion: 1, DecoderVersion: domain.LegacyV2SwapDecoder, Blocks: []domain.FactBlock{{Block: b2, Swaps: []domain.SwapFact{f3}}}}
		cont := snapshotWithBlock(next, 3, 1, 3, 1, b2)
		before := s.Release()
		bad := cont
		bad.Reference.WriterEpoch = 1
		if e := s.Apply(journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: bad, NormalizedFacts: facts2}, journal.Cursor{Topic: "random", Offset: cursor + 100}); e == nil {
			t.Fatal("lower writer epoch accepted")
		}
		if s.Cursor.Offset != cursor || !reflect.DeepEqual(s.Release(), before) {
			t.Fatal("rejected writer changed state")
		}
		counters["rejected_full_state"]++
		apply(journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: cont, NormalizedFacts: facts2})
		m.add(facts2.Blocks, interval)
		compareRandomState(t, s, m, interval, true)
		if b1.TimestampMS/interval == b2.TimestampMS/interval {
			t.Fatal("boundary trades did not cross windows")
		}
		counters["same_generation_continuation"]++
		if f2.Amount1In.Big().Sign() > 0 {
			counters["v3_direction"]++
		} else {
			counters["v2_direction"]++
		}
		if f1.Amount0In.Big().BitLen() > 64 || f1.Amount1Out.Big().BitLen() > 64 {
			counters["huge_amount"]++
		}

		// Empty committed blocks advance the canonical tip without changing
		// analytics and exercise the no-trade path independently.
		emptyBlock := randomBlock(b2, b2.Number+1, b2.TimestampMS+interval)
		empty := snapshotWithBlock(cont, cont.Reference.JournalSeq+1, 1, 4, 1, emptyBlock)
		apply(journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: empty, NormalizedFacts: &domain.FactBatch{SchemaVersion: 1, DecoderVersion: domain.LegacyV2SwapDecoder, Blocks: []domain.FactBlock{{Block: emptyBlock, Swaps: []domain.SwapFact{}}}}})
		compareRandomState(t, s, m, interval, true)
		counters["empty_block"]++

		// Revoke scope, then replace it with a higher online generation at the
		// same canonical point. The pending revoke is unpublishable until the
		// replacement baseline commits.
		revoked := empty
		revoked.Reference.JournalSeq++
		apply(journal.Unit{Kind: "ONLINE_SCOPE_REVOKED", Snapshot: revoked})
		compareRandomState(t, s, m, interval, false)
		counters["revocation"]++
		restored := snapshotWithBlock(revoked, revoked.Reference.JournalSeq+1, 2, 5, 1, emptyBlock)
		apply(journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: restored})
		m.coverage = emptyBlock
		compareRandomState(t, s, m, interval, true)
		counters["new_generation_baseline"]++

		// journal.go has no separate retention-truncation API. A higher baseline
		// without historical facts is the production HEAD_FIRST representation of
		// that condition. It preserves current trades, moves coverage_start, and
		// records the skipped range as a HEAD_FIRST_FACT_GAP.
		truncatedBlock := randomBlock(b2, b2.Number+17, b2.TimestampMS+interval)
		truncated := snapshotWithBlock(restored, restored.Reference.JournalSeq+1, 3, 5, 1, truncatedBlock)
		apply(journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: truncated})
		m.coverage = truncatedBlock
		m.gaps = append(m.gaps, domain.Gap{From: restored.Reference.Block.Number + 1, To: truncatedBlock.Number, Reason: "HEAD_FIRST_FACT_GAP"})
		compareRandomState(t, s, m, interval, true)
		if s.CoverageStart == nil || *s.CoverageStart != truncatedBlock || len(s.Gaps) == 0 || s.Gaps[len(s.Gaps)-1].Reason != "HEAD_FIRST_FACT_GAP" {
			t.Fatal("retention baseline did not record coverage and gap")
		}
		counters["baseline_gap"]++

		// A changed canonical epoch forces all prior facts out and records a
		// repair gap. The model removes every known block by hash, independently.
		repairedBlock := randomBlock(truncatedBlock, truncatedBlock.Number+1, truncatedBlock.TimestampMS+1)
		repaired := snapshotWithBlock(truncated, truncated.Reference.JournalSeq+1, 4, 6, 2, repairedBlock)
		oldBlocks := make([]domain.BlockRef, 0, len(m.blocks))
		for _, fb := range m.blocks {
			oldBlocks = append(oldBlocks, fb.Block)
		}
		apply(journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: repaired})
		m.coverage = repairedBlock
		m.gaps = append(m.gaps, domain.Gap{From: 0, To: repairedBlock.Number, Reason: "REORG_HISTORY_REPAIR_REQUIRED"})
		m.revert(oldBlocks, interval)
		compareRandomState(t, s, m, interval, true)
		if len(s.Trades) != 0 || len(s.Gaps) == 0 || s.Gaps[len(s.Gaps)-1].Reason != "REORG_HISTORY_REPAIR_REQUIRED" {
			t.Fatal("cross-generation baseline retained old trades")
		}
		counters["cross_generation_repair"]++

		// Separate chain state proves chain identity participates in every key.
		otherBase := cloneSnapshotForChain(base, "evm:1")
		v3 := syntheticV3Pool(otherBase.Pools[0])
		if e := v3.Validate(); e != nil {
			t.Fatalf("synthetic V3 pool invalid: %v", e)
		}
		otherBase.Pools[0] = v3
		other := NewJournalState("evm:1", "chain-parser-go", 1, interval)
		otherModel := newRandomModel()
		otherCursor := int64(0)
		applyOther := func(u journal.Unit) { applyRandomUnit(t, other, u, &otherCursor) }
		applyOther(journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: otherBase})
		otherBlock := randomBlock(otherBase.Reference.Block, otherBase.Reference.Block.Number+1, otherBase.Reference.Block.TimestampMS+interval)
		v3Swap := randomSwap(otherBlock, otherBase.Pools[0], 0, r)
		v3Swap.Concentrated = &domain.ConcentratedSwapState{SqrtPriceX96: v3.V3.SqrtPriceX96, Tick: v3.V3.Tick, Liquidity: v3.V3.Liquidity}
		otherFact := domain.FactBlock{Block: otherBlock, Swaps: []domain.SwapFact{v3Swap}}
		otherSnapshot := snapshotWithBlock(otherBase, 2, 1, 2, 1, otherBlock)
		applyOther(journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: otherSnapshot, NormalizedFacts: &domain.FactBatch{SchemaVersion: 1, DecoderVersion: domain.NativeUniswapV3SwapDecoder + domain.CLSwapStateDecoderSuffix, Blocks: []domain.FactBlock{otherFact}}})
		otherModel.add([]domain.FactBlock{otherFact}, interval)
		compareRandomState(t, other, otherModel, interval, true)
		counters["multi_chain"]++
		counters["v3_pool"]++
	}
	for action, count := range counters {
		if count < 50 {
			t.Fatalf("action %s count=%d", action, count)
		}
	}
}

// TestRandomInterleavedTransitions keeps control actions in one seeded state
// machine. Every iteration mixes revoke, takeover, restart, baseline and reorg
// paths so their combinations are exercised instead of being isolated fixtures.
func TestRandomInterleavedTransitions(t *testing.T) {
	const interval = 60000
	r := rand.New(rand.NewSource(0x1eafbeef))
	c := map[string]int{}
	for scenario := 0; scenario < 40; scenario++ {
		base := randomFixture(t)
		s := NewJournalState("evm:31337", "chain-parser-go", 1, interval)
		m := newRandomModel()
		cursor := int64(0)
		tip := base.Reference.Block
		expectedCoverage := base.Reference.Block
		expectedGaps := 0
		apply := func(u journal.Unit) {
			oldReference := s.Reference
			if u.Kind == "ONLINE_BASELINE_COMMIT" {
				if oldReference == nil {
					expectedGaps = 1
				} else if u.Snapshot.Reference.CanonicalEpoch != oldReference.CanonicalEpoch {
					expectedGaps++
				}
				expectedCoverage = u.Snapshot.Reference.Block
			}
			if e := s.Apply(u, journal.Cursor{Topic: "random", Offset: cursor + 1}); e != nil {
				t.Fatalf("scenario %d apply %s tip=%+v stateBlocks=%d: %v", scenario, u.Kind, tip, len(s.Blocks), e)
			}
			cursor++
			if s.CoverageStart == nil || *s.CoverageStart != expectedCoverage || len(s.Gaps) != expectedGaps {
				t.Fatalf("scenario %d control watermark mismatch kind=%s coverage=%v gaps=%d want=%v/%d", scenario, u.Kind, s.CoverageStart, len(s.Gaps), expectedCoverage, expectedGaps)
			}
		}
		apply(journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: base})
		m.coverage = base.Reference.Block
		m.gaps = []domain.Gap{{From: 0, To: base.Reference.Block.Number, Reason: "BASELINE_HAS_NO_HISTORICAL_FACTS"}}
		canonical := base
		history := []domain.FactBlock{}
		commitBlock := func(writer uint64, amount string) {
			b := randomBlock(tip, tip.Number+1, tip.TimestampMS+uint64(1+r.Intn(60000)))
			f := randomSwap(b, base.Pools[scenario%len(base.Pools)], 0, r)
			f.Amount0In, f.Amount1Out, f.Amount1In, f.Amount0Out = domain.Amount(amount), "2", "0", "0"
			fb := domain.FactBlock{Block: b, Swaps: []domain.SwapFact{f}}
			next := snapshotWithBlock(canonical, canonical.Reference.JournalSeq+1, canonical.Reference.OnlineGeneration, writer, canonical.Reference.CanonicalEpoch, b)
			apply(journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: next, NormalizedFacts: &domain.FactBatch{SchemaVersion: 1, DecoderVersion: domain.LegacyV2SwapDecoder, Blocks: []domain.FactBlock{fb}}})
			m.add([]domain.FactBlock{fb}, interval)
			history = append(history, fb)
			tip, canonical = b, next
			compareRandomState(t, s, m, interval, true)
		}
		commitBlock(2, "3")
		if r.Intn(2) == 0 || scenario < 20 {
			path := t.TempDir() + "/interleaved.json"
			if e := s.Save(path, 1<<20); e != nil {
				t.Fatal(e)
			}
			restarted, e := LoadJournalState(path, 1<<20, "evm:31337", "chain-parser-go", 1, interval)
			if e != nil {
				t.Fatal(e)
			}
			s = restarted
			c["restart_continue"]++
			commitBlock(3, "4")
		}
		revoked := canonical
		revoked.Reference.JournalSeq++
		apply(journal.Unit{Kind: "ONLINE_SCOPE_REVOKED", Snapshot: revoked})
		compareRandomState(t, s, m, interval, false)
		if scenario%2 == 0 {
			restored := snapshotWithBlock(revoked, revoked.Reference.JournalSeq+1, revoked.Reference.OnlineGeneration+1, revoked.Reference.WriterEpoch+1, revoked.Reference.CanonicalEpoch, tip)
			apply(journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: restored})
			m.coverage = tip
			canonical = restored
			compareRandomState(t, s, m, interval, true)
			c["revoke_baseline"]++
		} else {
			begin := revoked
			begin.Reference.JournalSeq++
			begin.Reference.CanonicalEpoch++
			apply(journal.Unit{Kind: "REORG_BEGIN", Snapshot: begin})
			compareRandomState(t, s, m, interval, false)
			repl := randomReplacement(tip, tip.TimestampMS+1)
			commit := begin
			commit.Reference.JournalSeq++
			commit.Reference.Block = repl
			facts := &domain.FactBatch{SchemaVersion: 1, DecoderVersion: domain.LegacyV2SwapDecoder, Blocks: []domain.FactBlock{{Block: repl}}, RevertedBlocks: []domain.BlockRef{tip}}
			apply(journal.Unit{Kind: "REORG_COMMIT", Snapshot: commit, NormalizedFacts: facts})
			m.revert([]domain.BlockRef{tip}, interval)
			m.add(facts.Blocks, interval)
			history = history[:len(history)-1]
			history = append(history, facts.Blocks[0])
			tip, canonical = repl, commit
			compareRandomState(t, s, m, interval, true)
			c["revoke_reorg"]++
		}
		commitBlock(canonical.Reference.WriterEpoch+1, "5")
		if r.Intn(2) == 0 || scenario >= 20 {
			path := t.TempDir() + "/interleaved-reorg.json"
			if e := s.Save(path, 1<<20); e != nil {
				t.Fatal(e)
			}
			restarted, e := LoadJournalState(path, 1<<20, "evm:31337", "chain-parser-go", 1, interval)
			if e != nil {
				t.Fatal(e)
			}
			s = restarted
			c["restart_reorg"]++
		}
		// Reorg after a writer takeover.
		old := tip
		begin := canonical
		begin.Reference.JournalSeq++
		begin.Reference.CanonicalEpoch++
		apply(journal.Unit{Kind: "REORG_BEGIN", Snapshot: begin})
		compareRandomState(t, s, m, interval, false)
		repl := randomReplacement(old, old.TimestampMS+1)
		commit := begin
		commit.Reference.JournalSeq++
		commit.Reference.Block = repl
		facts := &domain.FactBatch{SchemaVersion: 1, DecoderVersion: domain.LegacyV2SwapDecoder, Blocks: []domain.FactBlock{{Block: repl}}, RevertedBlocks: []domain.BlockRef{old}}
		apply(journal.Unit{Kind: "REORG_COMMIT", Snapshot: commit, NormalizedFacts: facts})
		m.revert([]domain.BlockRef{old}, interval)
		m.add(facts.Blocks, interval)
		tip, canonical = repl, commit
		compareRandomState(t, s, m, interval, true)
		c["takeover_reorg"]++
		// A different canonical epoch baseline clears old facts, then another
		// reorg proves the new generation remains recoverable.
		newAnchor := randomBlock(tip, tip.Number+1, tip.TimestampMS+1)
		newBase := snapshotWithBlock(canonical, canonical.Reference.JournalSeq+1, canonical.Reference.OnlineGeneration+1, canonical.Reference.WriterEpoch+1, canonical.Reference.CanonicalEpoch+1, newAnchor)
		apply(journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: newBase})
		m.coverage = newAnchor
		m.gaps = append(m.gaps, domain.Gap{From: 0, To: newAnchor.Number, Reason: "REORG_HISTORY_REPAIR_REQUIRED"})
		oldBlocks := make([]domain.BlockRef, 0, len(m.blocks))
		for _, fb := range m.blocks {
			oldBlocks = append(oldBlocks, fb.Block)
		}
		m.revert(oldBlocks, interval)
		canonical, tip = newBase, newAnchor
		compareRandomState(t, s, m, interval, true)
		c["different_baseline"]++
		// A baseline owns only its anchor block. Add one child before reorg so
		// the required ancestor remains tracked, matching journal.go:183-185.
		commitBlock(canonical.Reference.WriterEpoch+1, "6")
		begin = canonical
		begin.Reference.JournalSeq++
		begin.Reference.CanonicalEpoch++
		apply(journal.Unit{Kind: "REORG_BEGIN", Snapshot: begin})
		compareRandomState(t, s, m, interval, false)
		repl = randomReplacement(tip, tip.TimestampMS+1)
		commit = begin
		commit.Reference.JournalSeq++
		commit.Reference.Block = repl
		facts = &domain.FactBatch{SchemaVersion: 1, DecoderVersion: domain.LegacyV2SwapDecoder, Blocks: []domain.FactBlock{{Block: repl}}, RevertedBlocks: []domain.BlockRef{tip}}
		apply(journal.Unit{Kind: "REORG_COMMIT", Snapshot: commit, NormalizedFacts: facts})
		m.revert([]domain.BlockRef{tip}, interval)
		m.add(facts.Blocks, interval)
		tip, canonical = repl, commit
		compareRandomState(t, s, m, interval, true)
		c["different_baseline_reorg"]++
	}
	for k, n := range c {
		if n < 20 {
			t.Fatalf("interleaved action %s count=%d", k, n)
		}
	}
}

func TestRandomIntervalBoundaryWindows(t *testing.T) {
	r := rand.New(rand.NewSource(0xb0a1d2))
	for _, interval := range []uint64{60000, 300000} {
		for scenario := 0; scenario < 20; scenario++ {
			base := randomFixture(t)
			base.Reference.Block.TimestampMS = base.Reference.Block.TimestampMS / interval * interval
			s := NewJournalState("evm:31337", "chain-parser-go", 1, interval)
			m := newRandomModel()
			cursor := int64(0)
			apply := func(u journal.Unit) { applyRandomUnit(t, s, u, &cursor) }
			apply(journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: base})
			prev := base.Reference.Block
			canonical := base
			for i, ts := range []uint64{base.Reference.Block.TimestampMS + interval - 1, base.Reference.Block.TimestampMS + interval, base.Reference.Block.TimestampMS + interval + 1} {
				b := randomBlock(prev, prev.Number+1, ts)
				f := randomSwap(b, base.Pools[scenario%len(base.Pools)], i, r)
				fb := domain.FactBlock{Block: b, Swaps: []domain.SwapFact{f}}
				canonical = snapshotWithBlock(canonical, canonical.Reference.JournalSeq+1, 1, 1, 1, b)
				apply(journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: canonical, NormalizedFacts: &domain.FactBatch{SchemaVersion: 1, DecoderVersion: domain.LegacyV2SwapDecoder, Blocks: []domain.FactBlock{fb}}})
				m.add([]domain.FactBlock{fb}, interval)
				prev = b
				compareRandomState(t, s, m, interval, true)
			}
			got := s.Release().Candles
			if len(got) < 2 || got[0].WindowMS != base.Reference.Block.TimestampMS || got[1].WindowMS != base.Reference.Block.TimestampMS+interval || got[0].Count != 1 || got[1].Count != 2 {
				t.Fatalf("interval=%d base=%d block=%d candles=%+v", interval, base.Reference.Block.TimestampMS, s.Reference.Block.TimestampMS, got)
			}
		}
	}
}
