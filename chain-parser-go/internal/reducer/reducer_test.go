package reducer

import (
	"encoding/json"
	"fmt"
	"github.com/cockroachdb/pebble"
	"math"
	"math/big"
	"os"
	"strings"
	"testing"
	"time"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/journal"
)

func TestRecordsAtMaxUint64ReturnsEmptyPage(t *testing.T) {
	store, err := Open(t.TempDir(), "chain-parser-go", 1, 128)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	if err := store.db.Set([]byte("journal/00000000000000000001"), []byte(`{"kind":"test"}`), pebble.Sync); err != nil {
		t.Fatal(err)
	}
	records, err := store.Records(math.MaxUint64, 10)
	if err != nil {
		t.Fatal(err)
	}
	if len(records) != 0 {
		t.Fatalf("Records(MaxUint64) returned %d records", len(records))
	}
}

func baseline(t *testing.T) domain.Snapshot {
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

func TestPositionBoundaryMismatchRejectsCommitEvenAfterSwap(t *testing.T) {
	prior := &domain.V3State{
		TickSpacing: 60,
		TickWords:   []domain.V3BitmapWord{{WordPos: 0, Bitmap: "6"}},
		Ticks: []domain.V3Tick{
			{Tick: 60, LiquidityGross: "10", LiquidityNet: "10"},
			{Tick: 120, LiquidityGross: "10", LiquidityNet: "-10"},
		},
	}
	next := *prior
	next.Ticks = []domain.V3Tick{
		{Tick: 60, LiquidityGross: "13", LiquidityNet: "13"},
		{Tick: 120, LiquidityGross: "13", LiquidityNet: "-13"},
	}
	parent := domain.Snapshot{Pools: []domain.Pool{{PoolID: "pool", V3: prior}}}
	child := domain.Snapshot{Pools: []domain.Pool{{PoolID: "pool", V3: &next}}}
	blocks := []domain.FactBlock{{
		Swaps: []domain.SwapFact{{PoolID: "pool"}},
		Liquidity: []domain.LiquidityFact{{PoolID: "pool", Kind: "MINT", Concentrated: &domain.ConcentratedLiquidityChange{
			TickLower: 60, TickUpper: 120, Liquidity: "3",
		}}},
	}}
	if err := validateLiquidityTransition(parent, child, blocks, ""); err != nil {
		t.Fatal(err)
	}
	next.Ticks[1].LiquidityNet = "-12"
	if err := validateLiquidityTransition(parent, child, blocks, ""); err == nil || err.Error() != "V3_PARENT_TICK_LIQUIDITY_MISMATCH" {
		t.Fatal("stale tick liquidity survived a swap", err)
	}
}

func TestPancakeV2ParentTransitionsUseCoveredDecoderAndNativeFee(t *testing.T) {
	parent := baseline(t)
	parent.Reference.Block.ChainKey = "evm:56"
	parent.Reference.Block.TimestampMS = 1000
	parent.Pools = []domain.Pool{{
		ChainKey: "evm:56", PoolID: "pair", Protocol: "pancake-v2", Reserve0: "1000000", Reserve1: "1000000",
		V2: &domain.V2State{Factory: domain.BNBSmartChainPancakeV2Factory, CodeSHA256: domain.PancakeV2PairCodeSHA256,
			Swap: &domain.V2SwapState{BlockTimestampLast: 1, Price0CumulativeLast: "0", Price1CumulativeLast: "0"}},
	}}
	child := clone(parent)
	block := &child.Reference.Block
	block.ParentHash = block.Hash
	block.Hash = "0x" + strings.Repeat("c", 64)
	block.Number++
	block.TimestampMS = 2000
	blocks := []domain.FactBlock{{Block: *block}}
	clock := child.Pools[0].V2.Swap
	clock.RawBalance0 = "1000001"
	decoder := domain.NativeBNBV2SwapDecoder + domain.PairLiquidityDecoderSuffix
	if err := validateV2ParentTransitions(parent, child, blocks, decoder); err != nil {
		t.Fatal(err)
	}
	clock.Price0CumulativeLast = "1"
	for _, version := range []string{domain.NativeBNBV2SwapDecoder, domain.LegacyV2SwapDecoder + domain.PairLiquidityDecoderSuffix} {
		if err := validateV2ParentTransitions(parent, child, blocks, version); err != nil {
			t.Fatal("uncovered decoder", err)
		}
	}
	if err := validateV2ParentTransitions(parent, child, blocks, decoder); err == nil || err.Error() != "FACT_V2_COMPLETE_POST_CLOCK" {
		t.Fatal("unobserved price accepted", err)
	}
	clock.BlockTimestampLast = 2
	clock.Price0CumulativeLast = domain.Amount(new(big.Int).Lsh(big.NewInt(1), 112).String())
	clock.Price1CumulativeLast = clock.Price0CumulativeLast
	child.Pools[0].Reserve0, child.Pools[0].Reserve1 = "1010000", "990124"
	blocks[0].Liquidity = []domain.LiquidityFact{{PoolID: "pair", Kind: "SYNC", Amount0: "1010000", Amount1: "990124", LogIndex: 1}}
	blocks[0].Swaps = []domain.SwapFact{{PoolID: "pair", Amount0In: "10000", Amount1In: "0", Amount0Out: "0", Amount1Out: "9876", LogIndex: 2}}
	if err := validateV2ParentTransitions(parent, child, blocks, decoder); err != nil {
		t.Fatal(err)
	}
	child.Pools[0].Reserve1 = "990123"
	blocks[0].Liquidity[0].Amount1, blocks[0].Swaps[0].Amount1Out = "990123", "9877"
	if err := validateV2ParentTransitions(parent, child, blocks, domain.NativeBNBPancakeSwapDecoder+domain.PairLiquidityDecoderSuffix); err == nil || err.Error() != "V2_COMPLETE_SWAP_INVARIANT" {
		t.Fatal("overpayment accepted", err)
	}
}

func TestRecoveryReplaysFirstSwapAndClockAcrossQuietHead(t *testing.T) {
	base := domain.BlockRef{ChainKey: "evm:1", Number: 5, Hash: "parent", TimestampMS: 1000}
	middle := domain.BlockRef{ChainKey: base.ChainKey, Number: 6, ParentHash: base.Hash, Hash: "middle", TimestampMS: 2000}
	head := domain.BlockRef{ChainKey: base.ChainKey, Number: 7, ParentHash: middle.Hash, Hash: "head", TimestampMS: 3000}
	pair := func(x, y, price domain.Amount, stamp uint32) domain.Pool {
		return domain.Pool{PoolID: "pair", Protocol: domain.V2CompleteProtocol, Reserve0: x, Reserve1: y,
			V2: &domain.V2State{CodeSHA256: domain.V2CompletePairCodeSHA256,
				Swap: &domain.V2SwapState{BlockTimestampLast: stamp, Price0CumulativeLast: price, Price1CumulativeLast: price}}}
	}
	parent := domain.Snapshot{Reference: domain.SnapshotRef{Block: base}, Pools: []domain.Pool{pair("1000", "1000", "0", 1)}}
	price := domain.Amount(new(big.Int).Lsh(big.NewInt(1), 112).String())
	child := []domain.Pool{pair("1100", "910", price, 2)}
	blocks := []domain.FactBlock{{
		Block:     middle,
		Liquidity: []domain.LiquidityFact{{PoolID: "pair", Kind: "SYNC", LogIndex: 5, Amount0: "1100", Amount1: "910"}},
		Swaps:     []domain.SwapFact{{PoolID: "pair", LogIndex: 6, Amount0In: "100", Amount1In: "0", Amount0Out: "0", Amount1Out: "90"}},
	}, {Block: head}}
	verify := func() error {
		return ValidateRecoveryTransition(parent, head, child, blocks, domain.LegacyV2SwapDecoder+domain.PairLiquidityDecoderSuffix)
	}
	if err := verify(); err != nil {
		t.Fatal(err)
	}
	child[0].V2.Swap.BlockTimestampLast = 3
	if err := verify(); err == nil || err.Error() != "FACT_V2_COMPLETE_POST_CLOCK" {
		t.Fatalf("quiet head rewrote last Sync timestamp: %v", err)
	}
	child[0].V2.Swap.BlockTimestampLast = 2
	blocks[0].Swaps[0].Amount0In = "101"
	if err := verify(); err == nil || err.Error() != "V2_COMPLETE_SWAP_RESERVE_DELTA" {
		t.Fatalf("accepted swap inconsistent with parent: %v", err)
	}
	blocks[0].Swaps[0].Amount0In, blocks[0].Swaps[0].Amount1Out = "100", "91"
	child[0].Reserve1, blocks[0].Liquidity[0].Amount1 = "909", "909"
	if err := verify(); err == nil || err.Error() != "V2_COMPLETE_SWAP_INVARIANT" {
		t.Fatalf("accepted overpayment: %v", err)
	}
}

func TestCompleteV2CommitBindsFirstSwapAndAccumulatorToParent(t *testing.T) {
	address := func(digit string) string { return "0x" + strings.Repeat(digit, 40) }
	parent := baseline(t)
	parent.Reference.Block.ChainKey = "evm:1"
	parent.Reference.Block.TimestampMS = uint64(^uint32(0)) * 1000
	unitPrice := new(big.Int).Lsh(big.NewInt(1), 112)
	initialCumulative := new(big.Int).Lsh(big.NewInt(1), 256)
	initialCumulative.Sub(initialCumulative, unitPrice)
	parent.Pools = []domain.Pool{{
		ChainKey: "evm:1", PoolID: address("1"), Protocol: domain.V2CompleteProtocol,
		Token0: address("2"), Token1: address("3"), Reserve0: "1000", Reserve1: "1000",
		FeeNumerator: 3, FeeDenominator: 1000, AdapterVersion: domain.V2CompleteAdapterVersion, TokenBehavior: "standard",
		V2: &domain.V2State{Factory: address("4"), CodeSHA256: domain.V2CompletePairCodeSHA256,
			Swap: &domain.V2SwapState{RawBalance0: "1000", RawBalance1: "1000", Unlocked: true,
				BlockTimestampLast: ^uint32(0), Price0CumulativeLast: domain.Amount(initialCumulative.String()),
				Price1CumulativeLast: "0", FactoryCodeSHA256: domain.V2CompleteFactoryCodeSHA256,
				BankBlockHash: parent.Reference.Block.Hash, BankBlockNumber: parent.Reference.Block.Number,
				BankUnixTimestamp: parent.Reference.Block.TimestampMS / 1000}},
	}}
	var err error
	parent.Reference.ScopeHash, err = domain.ScopeHash(parent.Pools)
	if err != nil {
		t.Fatal(err)
	}
	parent.Reference.AdapterSetHash, err = domain.Hash([]string{domain.V2CompleteAdapterVersion})
	if err != nil {
		t.Fatal(err)
	}
	store, err := Open(t.TempDir(), "chain-parser-go", 1, 128)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	if err := store.InstallBaseline(parent); err != nil {
		t.Fatal(err)
	}
	child := clone(parent)
	child.Reference.JournalSeq++
	block := &child.Reference.Block
	block.ParentHash = block.Hash
	block.Hash = "0x" + strings.Repeat("c", 64)
	block.Number++
	block.TimestampMS += 1000
	pool := &child.Pools[0]
	pool.Reserve0, pool.Reserve1 = "1200", "1110"
	clock := pool.V2.Swap
	clock.RawBalance0, clock.RawBalance1 = pool.Reserve0, pool.Reserve1
	clock.BankBlockHash, clock.BankBlockNumber, clock.BankUnixTimestamp = block.Hash, block.Number, block.TimestampMS/1000
	clock.BlockTimestampLast, clock.Price0CumulativeLast, clock.Price1CumulativeLast = 0, "0", domain.Amount(unitPrice.String())
	tx := "0x" + strings.Repeat("d", 64)
	fact := func(index uint64, kind string, amount0, amount1 domain.Amount) domain.LiquidityFact {
		return domain.LiquidityFact{EventID: domain.SwapEventID(*block, 0, index), TxHash: tx,
			LogIndex: index, PoolID: pool.PoolID, Token0: pool.Token0, Token1: pool.Token1,
			Kind: kind, Amount0: amount0, Amount1: amount1, AmountUnit: domain.TokenAtomAmountUnit}
	}
	swap := domain.SwapFact{EventID: domain.SwapEventID(*block, 0, 2), TxHash: tx, LogIndex: 2,
		PoolID: pool.PoolID, Token0: pool.Token0, Token1: pool.Token1,
		Amount0In: "100", Amount1In: "0", Amount0Out: "0", Amount1Out: "90"}
	mint := fact(4, "MINT", "100", "200")
	mint.Sender = address("5")
	unit := journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: child, NormalizedFacts: &domain.FactBatch{
		SchemaVersion: 1, DecoderVersion: domain.NativeEthereumV2SwapDecoder + domain.PairLiquidityDecoderSuffix,
		Blocks: []domain.FactBlock{{Block: *block, Swaps: []domain.SwapFact{swap}, Liquidity: []domain.LiquidityFact{
			fact(1, "SYNC", "1100", "910"), fact(3, "SYNC", "1200", "1110"), mint,
		}}},
	}}
	facts := &unit.NormalizedFacts.Blocks[0]
	facts.Swaps[0].Amount0In = "101"
	if err := store.Prepare(unit); err == nil || err.Error() != "V2_COMPLETE_SWAP_RESERVE_DELTA" {
		t.Fatalf("first swap without parent reserve validation: %v", err)
	}
	facts.Swaps[0] = swap
	facts.Liquidity[2].Amount0 = "99"
	if err := store.Prepare(unit); err == nil || err.Error() != "V2_COMPLETE_MINT_RESERVE_DELTA" {
		t.Fatalf("incorrect Mint after a valid Swap: %v", err)
	}
	facts.Liquidity[2] = mint
	clock.Price0CumulativeLast = "1"
	if err := store.Prepare(unit); err == nil || err.Error() != "FACT_V2_COMPLETE_POST_CLOCK" {
		t.Fatalf("incorrect cumulative price: %v", err)
	}
	clock.Price0CumulativeLast = "0"
	if err := store.ApplyLocal(unit); err != nil {
		t.Fatalf("Pair rollovers and second same-block Sync: %v", err)
	}
}

func TestSingletonParentReplayChecksFirstCrossingAndQuietBlocks(t *testing.T) {
	startPrice, _ := domain.SqrtRatioAtTick(0)
	endPrice, _ := domain.SqrtRatioAtTick(60)
	parentCore := domain.ConcentratedState{
		SqrtPriceX96: domain.Amount(startPrice.String()), Liquidity: "100", TickSpacing: 60,
		TickWords: []domain.V3BitmapWord{{WordPos: -1}, {WordPos: 0}},
		Ticks: []domain.V3Tick{
			{Tick: -60, LiquidityGross: "100", LiquidityNet: "100"},
			{Tick: 60, LiquidityGross: "140", LiquidityNet: "-60"},
			{Tick: 120, LiquidityGross: "40", LiquidityNet: "-40"},
		},
	}
	childCore := parentCore
	childCore.SqrtPriceX96, childCore.Tick, childCore.Liquidity = domain.Amount(endPrice.String()), 60, "60"
	childCore.Ticks = append([]domain.V3Tick(nil), parentCore.Ticks...)
	childCore.Ticks[1] = domain.V3Tick{Tick: 60, LiquidityGross: "160", LiquidityNet: "-40"}
	childCore.Ticks[2] = domain.V3Tick{Tick: 120, LiquidityGross: "60", LiquidityNet: "-60"}
	poolID := "0x0101010101010101010101010101010101010101/0x0202020202020202020202020202020202020202020202020202020202020202"
	asSnapshot := func(core domain.ConcentratedState) domain.Snapshot {
		return domain.Snapshot{Pools: []domain.Pool{{
			PoolID: poolID, Protocol: "uniswap-v4", SingletonCL: &domain.SingletonCLState{Core: core},
		}}}
	}
	parent, child := asSnapshot(parentCore), asSnapshot(childCore)
	swap := &domain.ConcentratedSwapState{SqrtPriceX96: childCore.SqrtPriceX96, Tick: childCore.Tick, Liquidity: "60"}
	blocks := []domain.FactBlock{{
		Liquidity: []domain.LiquidityFact{{PoolID: poolID, LogIndex: 1, V4Position: &domain.SingletonPositionChange{
			TickLower: 60, TickUpper: 120, LiquidityDelta: "20",
		}}},
		Swaps: []domain.SwapFact{{PoolID: poolID, LogIndex: 2, Concentrated: swap,
			Amount0In: "0", Amount1In: "50", Amount0Out: "47", Amount1Out: "0"}},
	}}
	decoder := domain.LegacyV2SwapDecoder + domain.FullSingletonJournalDecoderSuffix
	if err := validateLiquidityTransition(parent, child, blocks, decoder); err != nil {
		t.Fatal(err)
	}
	swap.Liquidity, child.Pools[0].SingletonCL.Core.Liquidity = "59", "59"
	if err := validateLiquidityTransition(parent, child, blocks, decoder); err == nil ||
		err.Error() != "SINGLETON_SWAP_CROSSING_LIQUIDITY_MISMATCH" {
		t.Fatal(err)
	}

	quiet := asSnapshot(parentCore)
	quiet.Pools[0].SingletonCL.Core.Ticks = append([]domain.V3Tick(nil), parentCore.Ticks...)
	quiet.Pools[0].SingletonCL.Core.Ticks[1].LiquidityGross = "142"
	if err := validateLiquidityTransition(parent, quiet, []domain.FactBlock{{}}, decoder); err == nil ||
		err.Error() != "SINGLETON_SNAPSHOT_TICK_MISMATCH" {
		t.Fatal(err)
	}
	legacy := domain.LegacyV2SwapDecoder + domain.SingletonJournalDecoderSuffix
	if err := validateLiquidityTransition(parent, quiet, []domain.FactBlock{{}}, legacy); err != nil {
		t.Fatal(err)
	}
}
func TestSwapCrossingsUseLogOrderAcrossBlocks(t *testing.T) {
	const pool = "pool"
	parent := domain.Snapshot{Pools: []domain.Pool{{
		PoolID: pool,
		V3: &domain.V3State{
			TickSpacing: 60, Tick: -1, Liquidity: "10",
			TickWords: []domain.V3BitmapWord{{WordPos: -1, Bitmap: "0"}, {WordPos: 0, Bitmap: "5"}},
			Ticks: []domain.V3Tick{
				{Tick: 0, LiquidityGross: "20", LiquidityNet: "20"},
				{Tick: 120, LiquidityGross: "20", LiquidityNet: "-20"},
			},
		},
	}}}
	blocks := []domain.FactBlock{
		{
			Swaps: []domain.SwapFact{
				{PoolID: pool, LogIndex: 1, Concentrated: &domain.ConcentratedSwapState{Tick: 0, Liquidity: "30"}},
				{PoolID: pool, LogIndex: 3, Concentrated: &domain.ConcentratedSwapState{Tick: 60, Liquidity: "35"}},
				{PoolID: pool, LogIndex: 4, Concentrated: &domain.ConcentratedSwapState{Tick: 119, Liquidity: "35"}},
			},
			Liquidity: []domain.LiquidityFact{{
				PoolID: pool, LogIndex: 2, Kind: "MINT",
				Concentrated: &domain.ConcentratedLiquidityChange{TickLower: 60, TickUpper: 180, Liquidity: "5"},
			}},
		},
		{
			Swaps: []domain.SwapFact{
				{PoolID: pool, LogIndex: 1, Concentrated: &domain.ConcentratedSwapState{Tick: 0, Liquidity: "10"}},
			},
			Liquidity: []domain.LiquidityFact{{
				PoolID: pool, LogIndex: 0, Kind: "BURN",
				Concentrated: &domain.ConcentratedLiquidityChange{TickLower: 0, TickUpper: 120, Liquidity: "20"},
			}},
		},
	}
	if err := validateSwapCrossings(parent, domain.Snapshot{}, blocks); err != nil {
		t.Fatal(err)
	}
	blocks[0].Swaps[1].Concentrated.Liquidity = "34"
	if err := validateSwapCrossings(parent, domain.Snapshot{}, blocks); err == nil || err.Error() != "V3_SWAP_CROSSING_LIQUIDITY_MISMATCH" {
		t.Fatal("unexpected intermediate active liquidity was accepted", err)
	}
}

func TestAtomicReplayFencingAndHistoryIsolation(t *testing.T) {
	s := baseline(t)
	store, e := Open(t.TempDir(), "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	defer store.Close()
	if e = store.InstallBaseline(s); e != nil {
		t.Fatal(e)
	}
	next := s
	next.Reference.JournalSeq++
	next.Reference.Block.Number++
	next.Reference.Block.ParentHash = s.Reference.Block.Hash
	next.Reference.Block.Hash = "block101"
	next.Pools = append([]domain.Pool(nil), s.Pools...)
	next.Pools[0].Reserve0 = "1100000"
	if e = store.Commit(next); e != nil {
		t.Fatal(e)
	}
	if e = store.Commit(next); e != nil {
		t.Fatal("duplicate", e)
	}
	bad := next
	bad.Reference.WriterEpoch = 0
	if e = store.Commit(bad); e == nil {
		t.Fatal("old writer accepted")
	}
	if e = store.WriteHistory(s); e != nil {
		t.Fatal(e)
	}
	got, _ := store.Current()
	if got.Reference.Block.Hash != "block101" {
		t.Fatal("history wrote through")
	}
	if e = store.RevertTo(s.Reference.Block.Hash, 2); e != nil {
		t.Fatal(e)
	}
	got, _ = store.Current()
	if got.Pools[0].Reserve0 != s.Pools[0].Reserve0 || got.Reference.CanonicalEpoch != 2 {
		t.Fatal("undo failed")
	}
}
func TestRecoveryAndOldBaselineRejected(t *testing.T) {
	dir := t.TempDir()
	s := baseline(t)
	store, e := Open(dir, "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	if e = store.InstallBaseline(s); e != nil {
		t.Fatal(e)
	}
	store.Close()
	store, e = Open(dir, "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	defer store.Close()
	if _, ok := store.Current(); ok {
		t.Fatal("old cursor made ready")
	}
	s.Reference.OnlineGeneration = 2
	s.Reference.WriterEpoch = 2
	s.Reference.JournalSeq = 2
	if e = store.InstallBaseline(s); e != nil {
		t.Fatal(e)
	}
	s.Reference.OnlineGeneration = 1
	if e = store.InstallBaseline(s); e == nil {
		t.Fatal("old generation accepted")
	}
}
func TestPreparedIsDurableAndNotReady(t *testing.T) {
	dir := t.TempDir()
	s := baseline(t)
	store, e := Open(dir, "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	u := journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: s}
	if e = store.Prepare(u); e != nil {
		t.Fatal(e)
	}
	if _, ok := store.Current(); ok {
		t.Fatal("prepared became visible")
	}
	store.Close()
	store, e = Open(dir, "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	defer store.Close()
	pending, e := store.Prepared()
	if e != nil || pending == nil {
		t.Fatal(e)
	}
	cursor := journal.Cursor{Topic: "canonical.test", Partition: 0, Offset: 4}
	if e = store.ApplyPrepared(cursor); e != nil {
		t.Fatal(e)
	}
	boot, e := store.Bootstrap()
	if e != nil || boot.Cursor != cursor || boot.Snapshot.Reference != s.Reference {
		t.Fatal(boot, e)
	}
	pending, e = store.Prepared()
	if e != nil || pending != nil {
		t.Fatal("prepared not removed")
	}
}
func TestRecoverPreparedBlockRetainsUndoWithoutActivating(t *testing.T) {
	dir := t.TempDir()
	store, err := Open(dir, "chain-parser-go", 1, 128)
	if err != nil {
		t.Fatal(err)
	}
	defer func() { store.Close() }()
	base := baseline(t)
	if err = store.InstallBaseline(base); err != nil {
		t.Fatal(err)
	}
	next := clone(base)
	next.Reference.JournalSeq++
	next.Reference.Block.Number++
	next.Reference.Block.ParentHash = base.Reference.Block.Hash
	next.Reference.Block.Hash = "0x2222222222222222222222222222222222222222222222222222222222222222"
	unit := journal.Unit{
		Kind:     "BLOCK_COMMIT",
		Snapshot: next,
		NormalizedFacts: &domain.FactBatch{
			SchemaVersion:  1,
			DecoderVersion: "uniswap-v2/1",
			Blocks:         []domain.FactBlock{{Block: next.Reference.Block}},
		},
	}
	if err = store.Prepare(unit); err != nil {
		t.Fatal(err)
	}
	store.Close()
	reopened, err := Open(dir, "chain-parser-go", 1, 128)
	if err != nil {
		t.Fatal(err)
	}
	store = reopened

	cursor := journal.Cursor{Topic: "canonical.test", Offset: 12}
	conflict := unit
	facts := *unit.NormalizedFacts
	facts.DecoderVersion = "uniswap-v2/2"
	conflict.NormalizedFacts = &facts
	if err = store.RecoverPrepared(conflict, cursor); err == nil || err.Error() != "PREPARED_JOURNAL_CONFLICT" {
		t.Fatalf("conflicting unit recovery = %v", err)
	}
	if pending, err := store.Prepared(); err != nil || pending == nil || store.DurableRef() != base.Reference {
		t.Fatalf("conflict changed durable state: %v", err)
	}

	raw, err := journal.EncodeUnit(unit)
	if err != nil {
		t.Fatal(err)
	}
	committed, err := journal.DecodeUnit(raw)
	if err != nil {
		t.Fatal(err)
	}
	if err = store.RecoverPrepared(committed, cursor); err != nil {
		t.Fatal(err)
	}
	if _, ready := store.CurrentReference(); ready {
		t.Fatal("recovery activated the historical snapshot")
	}
	if _, err = store.Bootstrap(); err == nil {
		t.Fatal("recovery served the historical snapshot as a bootstrap")
	}
	if store.DurableRef() != next.Reference || store.cursor == nil || *store.cursor != cursor {
		t.Fatal("committed snapshot and cursor were not restored together")
	}
	if pending, err := store.Prepared(); err != nil || pending != nil {
		t.Fatalf("prepare survived recovery: %v", err)
	}
	parent, err := store.UndoParent(next)
	if err != nil || parent.Reference != base.Reference {
		t.Fatalf("recovered block lost its parent undo: %v", err)
	}
	records, err := store.Records(base.Reference.JournalSeq, 1)
	if err != nil || len(records) != 1 || records[0].NormalizedFacts == nil ||
		len(records[0].NormalizedFacts.Blocks) != 1 || records[0].NormalizedFacts.Blocks[0].Block != next.Reference.Block {
		t.Fatalf("recovered block lost its committed facts: %v", err)
	}
}

func TestExpiredAuthorityCannotBecomeReadyAfterPause(t *testing.T) {
	s := baseline(t)
	store, e := Open(t.TempDir(), "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	defer store.Close()
	store.SetAuthorityDeadline(time.Now().Add(-time.Second))
	if e = store.InstallBaseline(s); e != nil {
		t.Fatal(e)
	}
	if _, ready := store.Current(); ready {
		t.Fatal("expired writer advertised ready")
	}
}

func TestReorgBarrierDurableAndCommitBoundToBegin(t *testing.T) {
	dir := t.TempDir()
	s := baseline(t)
	store, e := Open(dir, "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	if e = store.InstallBaseline(s); e != nil {
		t.Fatal(e)
	}
	begin := clone(s)
	begin.Reference.CanonicalEpoch++
	begin.Reference.JournalSeq++
	if e = store.Prepare(journal.Unit{Kind: "REORG_BEGIN", Snapshot: begin}); e != nil {
		t.Fatal(e)
	}
	if _, ok := store.Current(); !ok {
		t.Fatal("uncommitted begin changed visibility")
	}
	if e = store.ApplyPrepared(journal.Cursor{Topic: "test", Offset: 4}); e != nil {
		t.Fatal(e)
	}
	if _, ok := store.Current(); ok {
		t.Fatal("begin remained ready")
	}
	if _, e = store.Bootstrap(); e == nil {
		t.Fatal("barrier bootstrap visible")
	}
	if store.DurableRef() != begin.Reference {
		t.Fatal("begin cursor not durable")
	}
	store.Close()
	store, e = Open(dir, "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	defer store.Close()
	if _, ok := store.Current(); ok {
		t.Fatal("restarted barrier ready")
	}
	commit := clone(begin)
	commit.Reference.JournalSeq++
	commit.Reference.Block.Hash = "new-branch"
	commit.Pools[0].Reserve0 = "900000"
	bad := clone(commit)
	bad.Reference.CanonicalEpoch++
	if e = store.Prepare(journal.Unit{Kind: "REORG_COMMIT", Snapshot: bad}); e == nil {
		t.Fatal("wrong epoch accepted")
	}
	if e = store.Prepare(journal.Unit{Kind: "REORG_COMMIT", Snapshot: commit}); e != nil {
		t.Fatal(e)
	}
	if e = store.ApplyPrepared(journal.Cursor{Topic: "test", Offset: 8}); e != nil {
		t.Fatal(e)
	}
	got, ok := store.Current()
	if !ok || got.Reference != commit.Reference || got.Pools[0].Reserve0 != "900000" {
		t.Fatal("commit not atomic")
	}
}

func TestDescendingUndoAndReplacementBranchRetention(t *testing.T) {
	store, e := Open(t.TempDir(), "chain-parser-go", 1, 4)
	if e != nil {
		t.Fatal(e)
	}
	defer store.Close()
	s := baseline(t)
	if e = store.InstallBaseline(s); e != nil {
		t.Fatal(e)
	}
	tip := clone(s)
	tip.Reference.JournalSeq++
	tip.Reference.Block.Number++
	tip.Reference.Block.ParentHash = s.Reference.Block.Hash
	tip.Reference.Block.Hash = "old101"
	if e = store.Commit(tip); e != nil {
		t.Fatal(e)
	}
	parent, e := store.UndoParent(tip)
	if e != nil || parent.Reference.Block != s.Reference.Block {
		t.Fatal(parent, e)
	}
	corrupt := clone(tip)
	corrupt.Reference.Block.Number++
	if _, e = store.UndoParent(corrupt); e == nil {
		t.Fatal("non-parent undo accepted")
	}
	begin := clone(tip)
	begin.Reference.JournalSeq++
	begin.Reference.CanonicalEpoch++
	if e = store.ApplyLocal(journal.Unit{Kind: "REORG_BEGIN", Snapshot: begin}); e != nil {
		t.Fatal(e)
	}
	ancestor := clone(s)
	ancestor.Reference = begin.Reference
	ancestor.Reference.JournalSeq++
	ancestor.Reference.Block = s.Reference.Block
	next := clone(ancestor)
	next.Reference.Block.Number++
	next.Reference.Block.ParentHash = s.Reference.Block.Hash
	next.Reference.Block.Hash = "new101"
	if e = store.StageReorg([]domain.Snapshot{ancestor, next}, 1<<20); e != nil {
		t.Fatal(e)
	}
	if _, ok := store.Current(); ok {
		t.Fatal("staged branch visible")
	}
	if e = store.ApplyLocal(journal.Unit{Kind: "REORG_COMMIT", Snapshot: next}); e != nil {
		t.Fatal(e)
	}
	parent, e = store.UndoParent(next)
	if e != nil || parent.Reference.Block != s.Reference.Block {
		t.Fatal("replacement undo missing", e)
	}
}

func TestAdvancingReorgPrunesUndoWithinWindow(t *testing.T) {
	store, e := Open(t.TempDir(), "chain-parser-go", 1, 3)
	if e != nil {
		t.Fatal(e)
	}
	defer store.Close()
	s := baseline(t)
	if e = store.InstallBaseline(s); e != nil {
		t.Fatal(e)
	}
	tip := clone(s)
	tip.Reference.JournalSeq++
	tip.Reference.Block.Number++
	tip.Reference.Block.ParentHash = s.Reference.Block.Hash
	tip.Reference.Block.Hash = "initial101"
	if e = store.Commit(tip); e != nil {
		t.Fatal(e)
	}
	for fork := 0; fork < 8; fork++ {
		parent, e := store.UndoParent(tip)
		if e != nil {
			t.Fatal(e)
		}
		begin := clone(tip)
		begin.Reference.CanonicalEpoch++
		begin.Reference.JournalSeq++
		if e = store.ApplyLocal(journal.Unit{Kind: "REORG_BEGIN", Snapshot: begin}); e != nil {
			t.Fatal(e)
		}
		ancestor := clone(parent)
		ancestor.Reference = begin.Reference
		ancestor.Reference.JournalSeq++
		ancestor.Reference.Block = parent.Reference.Block
		first := clone(ancestor)
		first.Reference.Block.Number++
		first.Reference.Block.ParentHash = ancestor.Reference.Block.Hash
		first.Reference.Block.Hash = fmt.Sprintf("fork%d-first", fork)
		last := clone(first)
		last.Reference.Block.Number++
		last.Reference.Block.ParentHash = first.Reference.Block.Hash
		last.Reference.Block.Hash = fmt.Sprintf("fork%d-last", fork)
		if e = store.StageReorg([]domain.Snapshot{ancestor, first, last}, 1<<20); e != nil {
			t.Fatal(e)
		}
		if e = store.ApplyLocal(journal.Unit{Kind: "REORG_COMMIT", Snapshot: last}); e != nil {
			t.Fatal(e)
		}
		tip = last
	}
	iter, e := store.db.NewIter(&pebble.IterOptions{LowerBound: []byte("undo/"), UpperBound: []byte("undo0")})
	if e != nil {
		t.Fatal(e)
	}
	defer iter.Close()
	count := 0
	for iter.First(); iter.Valid(); iter.Next() {
		var state domain.Snapshot
		if e = json.Unmarshal(iter.Value(), &state); e != nil {
			t.Fatal(e)
		}
		if state.Reference.Block.Number < tip.Reference.Block.Number-store.window {
			t.Fatal("undo below retention", state.Reference.Block.Number)
		}
		count++
	}
	if count > 4 {
		t.Fatal("unbounded retained undo", count)
	}
}

func TestEmptyHistoryGapListKeepsCrossLanguageArrayShape(t *testing.T) {
	store, e := Open(t.TempDir(), "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	defer store.Close()
	s := baseline(t)
	s.HistoryGaps = []domain.Gap{}
	if e = store.InstallBaseline(s); e != nil {
		t.Fatal(e)
	}
	current, _ := store.Current()
	raw, e := json.Marshal(current)
	if e != nil {
		t.Fatal(e)
	}
	var body map[string]json.RawMessage
	if e = json.Unmarshal(raw, &body); e != nil {
		t.Fatal(e)
	}
	if string(body["history_gaps"]) != "[]" {
		t.Fatal("empty history gaps must be array", string(body["history_gaps"]))
	}
}

func TestWeightedCurrentSnapshotCannotMutateStoredState(t *testing.T) {
	s := baseline(t)
	raw, e := os.ReadFile("../../test/contracts/weighted-state.json")
	if e != nil {
		t.Fatal(e)
	}
	var data struct {
		Pools []domain.Pool `json:"pools"`
	}
	if e = json.Unmarshal(raw, &data); e != nil {
		t.Fatal(e)
	}
	s.Pools = data.Pools
	s.Reference.ScopeHash, e = domain.ScopeHash(s.Pools)
	if e != nil {
		t.Fatal(e)
	}
	versions := []string{s.Pools[0].AdapterVersion}
	s.Reference.AdapterSetHash, e = domain.Hash(versions)
	if e != nil {
		t.Fatal(e)
	}
	store, e := Open(t.TempDir(), "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	defer store.Close()
	if e = store.InstallBaseline(s); e != nil {
		t.Fatal(e)
	}
	before, _ := domain.Hash(s)
	got, ready := store.Current()
	if !ready {
		t.Fatal("missing baseline")
	}
	got.Pools[0].Weighted.Weight0 = "1"
	got.Pools[0].Weighted.Scaling0 = "1"
	got.Pools[0].Weighted.Vault = "mutated"
	after, ready := store.Current()
	hash, _ := domain.Hash(after)
	if !ready || hash != before {
		t.Fatal("returned snapshot mutated durable state")
	}
}

func TestBootstrapHeadHasSameAtomicReadinessAndCursorAsFullBootstrap(t *testing.T) {
	snapshot := baseline(t)
	store, e := Open(t.TempDir(), "chain-parser-go", 1, 128)
	if e != nil {
		t.Fatal(e)
	}
	defer store.Close()
	if _, _, e = store.BootstrapHead(); e == nil {
		t.Fatal("head without committed state")
	}
	if e = store.Prepare(journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: snapshot}); e != nil {
		t.Fatal(e)
	}
	if _, _, e = store.BootstrapHead(); e == nil {
		t.Fatal("uncommitted head exposed")
	}
	cursor := journal.Cursor{Topic: "canonical.test", Partition: 0, Offset: 9007199254741033}
	if e = store.ApplyPrepared(cursor); e != nil {
		t.Fatal(e)
	}
	ref, position, e := store.BootstrapHead()
	if e != nil || ref != snapshot.Reference || position != cursor {
		t.Fatal(ref, position, e)
	}
	full, e := store.Bootstrap()
	if e != nil || full.Snapshot.Reference != ref || full.Cursor != position {
		t.Fatal(e)
	}
	store.SetAuthorityDeadline(time.Now().Add(-time.Second))
	if _, _, e = store.BootstrapHead(); e == nil {
		t.Fatal("expired owner head exposed")
	}
	store.Close()
	if _, _, e = store.BootstrapHead(); e == nil {
		t.Fatal("closed owner head exposed")
	}
}
