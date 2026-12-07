package journal

import (
	"encoding/json"
	"math/big"
	"os"
	"sort"
	"strings"
	"testing"
	"xone/chain-parser-go/internal/domain"
)

func fixture(t *testing.T) domain.Snapshot {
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

func TestCommittedTailTransitions(t *testing.T) {
	first := Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: fixture(t)}
	if e := validateTailTransition(first, first); e != nil {
		t.Fatal(e)
	}
	tests := []struct {
		name string
		kind string
		edit func(*domain.SnapshotRef)
		code string
	}{
		{"forward block", "BLOCK_COMMIT", func(r *domain.SnapshotRef) { r.JournalSeq++ }, ""},
		{"sequence gap", "BLOCK_COMMIT", func(r *domain.SnapshotRef) { r.JournalSeq += 2 }, "JOURNAL_SEQUENCE_GAP"},
		{"conflicting duplicate", "BLOCK_COMMIT", func(*domain.SnapshotRef) {}, "KAFKA_TAIL_SEQUENCE_CONFLICT"},
		{"another chain", "BLOCK_COMMIT", func(r *domain.SnapshotRef) { r.Block.ChainKey = "evm:1" }, "JOURNAL_OWNER_MISMATCH"},
		{"orphan reorg commit", "REORG_COMMIT", func(r *domain.SnapshotRef) { r.JournalSeq++ }, "KAFKA_TAIL_REORG_TRANSITION"},
		{"fresh baseline crosses gap", "ONLINE_BASELINE_COMMIT", func(r *domain.SnapshotRef) {
			r.JournalSeq += 3
			r.OnlineGeneration++
			r.WriterEpoch++
		}, ""},
	}
	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			next := first
			next.Kind = test.kind
			test.edit(&next.Snapshot.Reference)
			e := validateTailTransition(first, next)
			if test.code == "" && e != nil || test.code != "" && (e == nil || e.Error() != test.code) {
				t.Fatalf("expected %q, got %v", test.code, e)
			}
		})
	}
}
func TestCommitBarrierAndChunkIntegrity(t *testing.T) {
	s := fixture(t)
	frames, e := Encode(Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: s}, 1024)
	if e != nil {
		t.Fatal(e)
	}
	a := NewAssembler(8 << 20)
	for i, f := range frames {
		unit, e := a.Push(f)
		if e != nil {
			t.Fatal(e)
		}
		if i < len(frames)-1 && unit != nil {
			t.Fatal("partial published")
		}
		if i == len(frames)-1 && (unit == nil || unit.Snapshot.Reference != s.Reference) {
			t.Fatal("missing commit")
		}
	}
	a = NewAssembler(8 << 20)
	a.Push(frames[0])
	if _, e = a.Push(frames[len(frames)-1]); e == nil {
		t.Fatal("missing chunks accepted")
	}
	frames[1].DataHex = "00"
	a = NewAssembler(8 << 20)
	for _, f := range frames {
		_, e = a.Push(f)
		if e != nil {
			return
		}
	}
	t.Fatal("bad checksum accepted")
}
func TestUnknownSchemaAndInterleavingRejected(t *testing.T) {
	s := fixture(t)
	frames, _ := Encode(Unit{Kind: "BLOCK_COMMIT", Snapshot: s}, 1024)
	frames[0].SchemaVersion = 2
	if _, e := NewAssembler(8 << 20).Push(frames[0]); e == nil {
		t.Fatal("unknown schema")
	}
	frames[0].SchemaVersion = 1
	a := NewAssembler(8 << 20)
	a.Push(frames[0])
	if _, e := a.Push(frames[0]); e == nil {
		t.Fatal("interleaved commit")
	}
}
func TestCrossLanguageJournalGolden(t *testing.T) {
	b, e := os.ReadFile("../../test/contracts/journal-frames.json")
	if e != nil {
		t.Fatal(e)
	}
	var frames []Frame
	if e = json.Unmarshal(b, &frames); e != nil {
		t.Fatal(e)
	}
	a := NewAssembler(8 << 20)
	var last *Unit
	for _, f := range frames {
		last, e = a.Push(f)
		if e != nil {
			t.Fatal(e)
		}
	}
	if last == nil || last.Snapshot.Reference != fixture(t).Reference {
		t.Fatal("cross-language frame contract")
	}
}
func TestProtobufWireRejectsJSONFrames(t *testing.T) {
	s := fixture(t)
	frames, e := Encode(Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: s}, 1024)
	if e != nil {
		t.Fatal(e)
	}
	b, _ := json.Marshal(frames[0])
	if _, e = DecodeFrame(append([]byte(`{"schema_version":1,`), b[1:]...)); e == nil {
		t.Fatal("duplicate field")
	}
	if _, e = DecodeFrame(append([]byte(`{"unknown":1,`), b[1:]...)); e == nil {
		t.Fatal("unknown field")
	}
}
func TestKafkaFrameActuallyUsesProtobuf(t *testing.T) {
	frames, e := Encode(Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: fixture(t)}, 1024)
	if e != nil {
		t.Fatal(e)
	}
	for _, frame := range frames {
		raw, e := EncodeFrame(frame)
		if e != nil {
			t.Fatal(e)
		}
		if len(raw) == 0 || raw[0] == '{' {
			t.Fatal("JSON on Kafka wire")
		}
		back, e := DecodeFrame(raw)
		if e != nil || back.Reference != frame.Reference || back.DataHex != frame.DataHex {
			t.Fatal(back, e)
		}
	}
}

func TestReorgBeginWireBarrier(t *testing.T) {
	s := fixture(t)
	s.Reference.CanonicalEpoch++
	s.Reference.JournalSeq++
	frames, e := Encode(Unit{Kind: "REORG_BEGIN", Snapshot: s}, 1024)
	if e != nil {
		t.Fatal(e)
	}
	a := NewAssembler(1 << 20)
	var got *Unit
	for _, f := range frames {
		got, e = a.Push(f)
		if e != nil {
			t.Fatal(e)
		}
	}
	if got == nil || got.Kind != "REORG_BEGIN" || got.Snapshot.Reference != s.Reference {
		t.Fatal("lost reorg barrier")
	}
}

func TestNormalizedFactsSurviveBinaryJournal(t *testing.T) {
	s := fixture(t)
	fact := domain.SwapFact{EventID: domain.SwapEventID(s.Reference.Block, 0, 1), TxHash: "0x" + strings.Repeat("a", 64), PoolID: s.Pools[0].PoolID, Token0: s.Pools[0].Token0, Token1: s.Pools[0].Token1, LogIndex: 1, Amount0In: "10", Amount1In: "0", Amount0Out: "0", Amount1Out: "20"}
	u := Unit{Kind: "BLOCK_COMMIT", Snapshot: s, NormalizedFacts: &domain.FactBatch{SchemaVersion: 1, DecoderVersion: "uniswap-v2/1", Blocks: []domain.FactBlock{{Block: s.Reference.Block, Swaps: []domain.SwapFact{fact}}}}}
	raw, e := EncodeUnit(u)
	if e != nil {
		t.Fatal(e)
	}
	got, e := DecodeUnit(raw)
	if e != nil || got.NormalizedFacts == nil || got.NormalizedFacts.Blocks[0].Swaps[0] != fact {
		t.Fatal(got, e)
	}
}

func TestNativeBNBPancakeV2FactsRoundTripAndRequireNewDecoder(t *testing.T) {
	s := fixture(t)
	s.Reference.Block.ChainKey = "evm:56"
	s.Pools = s.Pools[:1]
	p := &s.Pools[0]
	p.ChainKey, p.Protocol, p.AdapterVersion = "evm:56", "pancake-v2", "pancake-v2/core-1"
	p.PoolID, p.Token0, p.Token1 = "0x"+strings.Repeat("10", 20), "0x"+strings.Repeat("20", 20), "0x"+strings.Repeat("30", 20)
	p.FeeNumerator, p.FeeDenominator = 25, 10000
	p.V2 = &domain.V2State{Factory: "0x" + strings.Repeat("11", 20), CodeSHA256: strings.Repeat("aa", 32)}
	s.Reference.ScopeHash, _ = domain.ScopeHash(s.Pools)
	s.Reference.AdapterSetHash, _ = domain.Hash([]string{p.AdapterVersion})
	block := s.Reference.Block
	fact := domain.SwapFact{EventID: domain.SwapEventID(block, 1, 2), TxHash: "0x" + strings.Repeat("ab", 32), TxIndex: 1, LogIndex: 2,
		PoolID: p.PoolID, Token0: p.Token0, Token1: p.Token1, Amount0In: "10", Amount1In: "0", Amount0Out: "0", Amount1Out: "8"}
	u := Unit{Kind: "BLOCK_COMMIT", Snapshot: s, NormalizedFacts: &domain.FactBatch{SchemaVersion: 1,
		DecoderVersion: domain.NativeBNBV2SwapDecoder, Blocks: []domain.FactBlock{{Block: block, Swaps: []domain.SwapFact{fact}}}}}
	raw, err := EncodeUnit(u)
	if err != nil {
		t.Fatal(err)
	}
	got, err := DecodeUnit(raw)
	if err != nil || got.NormalizedFacts == nil || got.NormalizedFacts.DecoderVersion != domain.NativeBNBV2SwapDecoder ||
		got.NormalizedFacts.Blocks[0].Swaps[0] != fact {
		t.Fatal(got, err)
	}
	u.NormalizedFacts.DecoderVersion = domain.LegacyV2SwapDecoder
	if _, err := EncodeUnit(u); err == nil || err.Error() != "FACT_POOL_SCOPE" {
		t.Fatal("legacy decoder accepted Pancake scope", err)
	}
}

func TestAvalancheSettlementJournalBindsIntermediateBlocks(t *testing.T) {
	s := fixture(t)
	s.Reference.Block.ChainKey = "evm:43114"
	for i := range s.Pools {
		s.Pools[i].ChainKey = "evm:43114"
	}
	old := s.Reference.Block
	first := old
	first.Number++
	first.ParentHash, first.Hash = old.Hash, "0x"+strings.Repeat("b", 64)
	tip := first
	tip.Number++
	tip.ParentHash, tip.Hash = first.Hash, "0x"+strings.Repeat("c", 64)
	s.Reference.Block = tip
	u := Unit{Kind: "BLOCK_COMMIT", Snapshot: s, NormalizedFacts: &domain.FactBatch{
		SchemaVersion: 1, DecoderVersion: domain.AvalancheSettlementDecoder,
		Blocks: []domain.FactBlock{{Block: first}, {Block: tip}},
	}}
	raw, err := EncodeUnit(u)
	if err != nil {
		t.Fatal(err)
	}
	got, err := DecodeUnit(raw)
	if err != nil || !got.Extends(old) || len(got.NormalizedFacts.Blocks) != 2 {
		t.Fatal(got, err)
	}
	u.NormalizedFacts.Blocks[0].Block.Hash = "0x" + strings.Repeat("d", 64)
	if _, err = EncodeUnit(u); err == nil || err.Error() != "FACT_BLOCK_SEQUENCE" {
		t.Fatal("accepted a disconnected intermediate block", err)
	}
}

func TestSettlementChecksLastPairSyncAgainstCommittedReserves(t *testing.T) {
	s := fixture(t)
	s.Reference.Block.ChainKey = "evm:43114"
	s.Pools = s.Pools[:1]
	pool := &s.Pools[0]
	pool.ChainKey = s.Reference.Block.ChainKey
	pool.Token0, pool.Token1 = "0x"+strings.Repeat("01", 20), "0x"+strings.Repeat("02", 20)
	first := s.Reference.Block
	tip := first
	tip.Number++
	tip.ParentHash, tip.Hash = first.Hash, "0x"+strings.Repeat("c", 64)
	s.Reference.Block = tip
	sync := func(block domain.BlockRef, amount domain.Amount) domain.LiquidityFact {
		return domain.LiquidityFact{
			EventID: domain.SwapEventID(block, 0, 0), TxHash: "0x" + strings.Repeat("b", 64),
			PoolID: pool.PoolID, Token0: pool.Token0, Token1: pool.Token1,
			Kind: "SYNC", AmountUnit: domain.TokenAtomAmountUnit, Amount0: amount, Amount1: pool.Reserve1,
		}
	}
	u := Unit{Kind: "BLOCK_COMMIT", Snapshot: s, NormalizedFacts: &domain.FactBatch{
		SchemaVersion: 1, DecoderVersion: domain.AvalancheSettlementDecoder + domain.PairLiquidityDecoderSuffix,
		Blocks: []domain.FactBlock{
			{Block: first, Liquidity: []domain.LiquidityFact{sync(first, "1")}},
			{Block: tip, Liquidity: []domain.LiquidityFact{sync(tip, pool.Reserve0)}},
		},
	}}
	if err := u.ValidateFacts(); err != nil {
		t.Fatal(err)
	}
	u.NormalizedFacts.Blocks[1].Liquidity = nil
	if err := u.ValidateFacts(); err == nil || err.Error() != "V2_SYNC_RESERVE_MISMATCH" {
		t.Fatal("last sync before the tip must match committed reserves", err)
	}
}

func TestConcentratedSwapStateBindsTipAfterLaterMint(t *testing.T) {
	s := fixture(t)
	s.Reference.Block.ChainKey = "evm:43114"
	s.Pools = s.Pools[:1]
	p := &s.Pools[0]
	p.ChainKey, p.Protocol = "evm:43114", "uniswap-v3"
	p.Token0, p.Token1 = "0x"+strings.Repeat("01", 20), "0x"+strings.Repeat("02", 20)
	price, err := domain.SqrtRatioAtTick(0)
	if err != nil {
		t.Fatal(err)
	}
	p.V3 = &domain.V3State{TickSpacing: 60, SqrtPriceX96: domain.Amount(price.String()), Liquidity: "15"}
	first := s.Reference.Block
	tip := first
	tip.Number++
	tip.ParentHash, tip.Hash = first.Hash, "0x"+strings.Repeat("c", 64)
	s.Reference.Block = tip
	swap := domain.SwapFact{EventID: domain.SwapEventID(first, 0, 7), TxHash: first.Hash, LogIndex: 7,
		PoolID: p.PoolID, Token0: p.Token0, Token1: p.Token1, Amount0In: "1", Amount1In: "0", Amount0Out: "0", Amount1Out: "1",
		Concentrated: &domain.ConcentratedSwapState{SqrtPriceX96: p.V3.SqrtPriceX96, Liquidity: "10"}}
	mint := domain.LiquidityFact{EventID: domain.SwapEventID(tip, 0, 0), TxHash: tip.Hash,
		PoolID: p.PoolID, Token0: p.Token0, Token1: p.Token1, Kind: "MINT", Sender: p.Token0,
		AmountUnit: domain.TokenAtomAmountUnit, Amount0: "0", Amount1: "0",
		Concentrated: &domain.ConcentratedLiquidityChange{Owner: p.Token1, TickLower: -60, TickUpper: 60, Liquidity: "5"}}
	u := Unit{Kind: "BLOCK_COMMIT", Snapshot: s, NormalizedFacts: &domain.FactBatch{
		SchemaVersion:  1,
		DecoderVersion: domain.AvalancheSettlementDecoder + domain.CLLiquidityDecoderSuffix + domain.CLSwapStateDecoderSuffix,
		Blocks:         []domain.FactBlock{{Block: first, Swaps: []domain.SwapFact{swap}}, {Block: tip, Liquidity: []domain.LiquidityFact{mint}}},
	}}
	if err = u.ValidateFacts(); err != nil {
		t.Fatal(err)
	}
	wire, err := factsToProto(u.NormalizedFacts)
	if err != nil {
		t.Fatal(err)
	}
	u.NormalizedFacts, err = factsFromProto(wire)
	if err != nil || u.NormalizedFacts.Blocks[0].Swaps[0].Concentrated == nil || *u.NormalizedFacts.Blocks[0].Swaps[0].Concentrated != *swap.Concentrated {
		t.Fatal("lost concentrated swap state on the wire", err)
	}
	p.V3.Liquidity = "10"
	if err = u.ValidateFacts(); err == nil || err.Error() != "V3_ACTIVE_LIQUIDITY_MISMATCH" {
		t.Fatal("unreplayed liquidity was accepted", err)
	}

	// An initialization-only anchor has zero liquidity. A subsequent mint
	// with a reset log index must still contribute to the committed state.
	init := domain.LiquidityFact{
		EventID: swap.EventID, TxHash: swap.TxHash, LogIndex: swap.LogIndex,
		PoolID: p.PoolID, Token0: p.Token0, Token1: p.Token1, Kind: "INITIALIZE",
		AmountUnit: domain.TokenAtomAmountUnit, Amount0: "0", Amount1: "0",
		Initialization: &domain.ConcentratedSwapState{SqrtPriceX96: p.V3.SqrtPriceX96, Liquidity: "0"},
	}
	u.NormalizedFacts.DecoderVersion = domain.AvalancheSettlementDecoder + domain.CLLiquidityDecoderSuffix + domain.CLInitializationDecoderSuffix
	u.NormalizedFacts.Blocks[0].Swaps = nil
	u.NormalizedFacts.Blocks[0].Liquidity = []domain.LiquidityFact{init}
	p.V3.Liquidity = "5"
	p.V3.TickWords = []domain.V3BitmapWord{
		{WordPos: -1, Bitmap: domain.Amount(new(big.Int).Lsh(big.NewInt(1), 255).String())},
		{WordPos: 0, Bitmap: "2"},
	}
	p.V3.Ticks = []domain.V3Tick{
		{Tick: -60, LiquidityGross: "5", LiquidityNet: "5"},
		{Tick: 60, LiquidityGross: "5", LiquidityNet: "-5"},
	}
	if err = u.ValidateFacts(); err != nil {
		t.Fatal(err)
	}
	wire, err = factsToProto(u.NormalizedFacts)
	if err != nil {
		t.Fatal(err)
	}
	u.NormalizedFacts, err = factsFromProto(wire)
	if err != nil || u.NormalizedFacts.Blocks[0].Liquidity[0].Initialization == nil || *u.NormalizedFacts.Blocks[0].Liquidity[0].Initialization != *init.Initialization {
		t.Fatal("lost initialization on the wire", err)
	}
	p.V3.Ticks[0].LiquidityGross = "7"
	if err = u.ValidateFacts(); err == nil || err.Error() != "V3_INITIALIZED_TICK_LIQUIDITY_MISMATCH" {
		t.Fatal("unreplayed initialized tick was accepted", err)
	}
	p.V3.Ticks[0].LiquidityGross = "5"
	p.V3.Liquidity = "0"
	if err = u.ValidateFacts(); err == nil || err.Error() != "V3_ACTIVE_LIQUIDITY_MISMATCH" {
		t.Fatal("missing liquidity after initialization was accepted", err)
	}
}

func TestProtocNormalizedFactsGolden(t *testing.T) {
	raw, e := os.ReadFile("../../test/contracts/normalized-facts.json")
	if e != nil {
		t.Fatal(e)
	}
	var frames []Frame
	if e = json.Unmarshal(raw, &frames); e != nil {
		t.Fatal(e)
	}
	a := NewAssembler(1 << 20)
	var got *Unit
	for _, f := range frames {
		got, e = a.Push(f)
		if e != nil {
			t.Fatal(e)
		}
	}
	if got == nil || got.NormalizedFacts == nil || got.NormalizedFacts.Blocks[0].Swaps[0].Amount0In != "115792089237316195423570985008687907853269984665640564039457584007913129639935" {
		t.Fatal(got)
	}
}

func TestCanonicalUnitIdentityIgnoresPrivateRepeatedFieldShape(t *testing.T) {
	s := fixture(t)
	u := Unit{Kind: "BLOCK_COMMIT", Snapshot: s, NormalizedFacts: &domain.FactBatch{SchemaVersion: 1, DecoderVersion: "uniswap-v2/1", Blocks: []domain.FactBlock{{Block: s.Reference.Block}}}}
	raw, e := EncodeUnit(u)
	if e != nil {
		t.Fatal(e)
	}
	decoded, e := DecodeUnit(raw)
	if e != nil {
		t.Fatal(e)
	}
	a, e := u.CanonicalHash()
	if e != nil {
		t.Fatal(e)
	}
	b, e := decoded.CanonicalHash()
	if e != nil || a != b {
		t.Fatal("wire-equivalent units conflict", e)
	}
}

func TestIndependentProtocV3ProofAndSignedNet(t *testing.T) {
	raw, e := os.ReadFile("../../test/contracts/v3-journal-frames.json")
	if e != nil {
		t.Fatal(e)
	}
	var frames []Frame
	if e = json.Unmarshal(raw, &frames); e != nil {
		t.Fatal(e)
	}
	a := NewAssembler(1 << 20)
	var got *Unit
	for _, frame := range frames {
		got, e = a.Push(frame)
		if e != nil {
			t.Fatal(e)
		}
	}
	if got == nil || got.Snapshot.Pools[0].V3 == nil || got.Snapshot.Pools[0].V3.Ticks[2].LiquidityNet != "-2000000000" {
		t.Fatal("wire proof or sign lost")
	}
}

func TestProtocDifferentDexVersionStatesRemainDistinct(t *testing.T) {
	raw, e := os.ReadFile("../../test/contracts/dex-version-frames.json")
	if e != nil {
		t.Fatal(e)
	}
	var frames []Frame
	if e = json.Unmarshal(raw, &frames); e != nil {
		t.Fatal(e)
	}
	assembler := NewAssembler(1 << 20)
	var unit *Unit
	for _, f := range frames {
		unit, e = assembler.Push(f)
		if e != nil {
			t.Fatal(e)
		}
	}
	if unit == nil || len(unit.Snapshot.Pools) != 6 {
		t.Fatal("version scope lost")
	}
	for _, p := range unit.Snapshot.Pools {
		profile, ok := domain.Protocol(p.Protocol)
		if !ok || profile.AdapterVersion != p.AdapterVersion {
			t.Fatal("wrong version")
		}
		if p.Protocol == "pancake-v3" && p.V3.FeeProtocol != 209718400 {
			t.Fatal("wide fee lost")
		}
		if profile.Family == "v2" && p.V2 == nil {
			t.Fatal("identity lost")
		}
	}
}

func TestIndependentStableProtocolWireProof(t *testing.T) {
	raw, e := os.ReadFile("../../test/contracts/stable-frames.json")
	if e != nil {
		t.Fatal(e)
	}
	var frames []Frame
	if e = json.Unmarshal(raw, &frames); e != nil {
		t.Fatal(e)
	}
	a := NewAssembler(1 << 20)
	var unit *Unit
	for _, f := range frames {
		unit, e = a.Push(f)
		if e != nil {
			t.Fatal(e)
		}
	}
	if unit == nil || len(unit.Snapshot.Pools) != 5 {
		t.Fatal("missing stable scopes")
	}
	for _, p := range unit.Snapshot.Pools {
		if p.Protocol == "aerodrome-slipstream" {
			if p.V3 == nil || p.V3.FactoryCodeSHA256 == "" {
				t.Fatal("Slipstream dependency missing")
			}
		} else if p.Stable == nil || p.Stable.Rate0 == "0" {
			t.Fatal("stable state missing")
		}
	}
}

func TestIndependentSingletonProtocolWireProof(t *testing.T) {
	raw, e := os.ReadFile("../../test/contracts/singleton-frames.json")
	if e != nil {
		t.Fatal(e)
	}
	var frames []Frame
	if e = json.Unmarshal(raw, &frames); e != nil {
		t.Fatal(e)
	}
	a := NewAssembler(1 << 20)
	var unit *Unit
	for _, f := range frames {
		unit, e = a.Push(f)
		if e != nil {
			t.Fatal(e)
		}
	}
	if unit == nil || len(unit.Snapshot.Pools) != 2 {
		t.Fatal("missing singleton scopes")
	}
	for _, p := range unit.Snapshot.Pools {
		if e = p.Validate(); e != nil {
			t.Fatal(e)
		}
		if p.SingletonCL == nil || p.V3 != nil || p.SingletonCL.ProtocolFee1 != 500 || p.SingletonCL.Core.Ticks[2].LiquidityNet != "-2000000000" {
			t.Fatal("singleton identity or core lost")
		}
		t.Run(p.Protocol, func(t *testing.T) {
			snapshot := unit.Snapshot
			snapshot.Pools = []domain.Pool{p}
			block := snapshot.Reference.Block
			core := p.SingletonCL.Core
			swap := domain.SwapFact{
				EventID: domain.SwapEventID(block, 0, 1), TxHash: block.Hash, LogIndex: 1,
				PoolID: p.PoolID, Token0: p.Token0, Token1: p.Token1,
				Amount0In: "3", Amount1In: "0", Amount0Out: "0", Amount1Out: "1",
				Concentrated: &domain.ConcentratedSwapState{
					SqrtPriceX96: core.SqrtPriceX96, Tick: core.Tick, Liquidity: core.Liquidity,
				},
			}
			position := domain.LiquidityFact{
				EventID: domain.SwapEventID(block, 0, 2), TxHash: block.Hash, LogIndex: 2,
				PoolID: p.PoolID, Token0: p.Token0, Token1: p.Token1, Kind: "MODIFY_LIQUIDITY",
			}
			change := &domain.SingletonPositionChange{Owner: p.Token0, Salt: block.Hash, TickLower: -600, TickUpper: 600, LiquidityDelta: "0"}
			if p.Protocol == "pancake-infinity-cl" {
				swap.InfinityFee = &domain.InfinityCLHistoryFee{TotalPips: p.SingletonCL.LPFee}
				position.InfinityCLPosition = change
			} else {
				position.V4Position = change
			}
			update := Unit{Kind: "BLOCK_COMMIT", Snapshot: snapshot, NormalizedFacts: &domain.FactBatch{
				SchemaVersion: 1, DecoderVersion: domain.LegacyV2SwapDecoder + domain.SingletonJournalDecoderSuffix,
				Blocks: []domain.FactBlock{{Block: block, Swaps: []domain.SwapFact{swap}, Liquidity: []domain.LiquidityFact{position}}},
			}}
			if err := update.ValidateFacts(); err != nil {
				t.Fatal(err)
			}
			wire, err := factsToProto(update.NormalizedFacts)
			if err != nil {
				t.Fatal(err)
			}
			update.NormalizedFacts, err = factsFromProto(wire)
			if err != nil {
				t.Fatal(err)
			}
			if err = update.ValidateFacts(); err != nil {
				t.Fatal(err)
			}
			last := &update.NormalizedFacts.Blocks[0].Liquidity[0]
			if last.V4Position != nil {
				last.V4Position.LiquidityDelta = "1"
			} else {
				last.InfinityCLPosition.LiquidityDelta = "1"
			}
			if err = update.ValidateFacts(); err == nil || err.Error() != "SINGLETON_SNAPSHOT_RECEIPT_MISMATCH" {
				t.Fatal(err)
			}
		})
	}
}

func TestIndependentRaydiumCreatorProtocWire(t *testing.T) {
	raw, e := os.ReadFile("../../test/contracts/raydium-frames.json")
	if e != nil {
		t.Fatal(e)
	}
	var frames []Frame
	if e = json.Unmarshal(raw, &frames); e != nil {
		t.Fatal(e)
	}
	a := NewAssembler(1 << 20)
	var u *Unit
	for _, f := range frames {
		u, e = a.Push(f)
		if e != nil {
			t.Fatal(e)
		}
	}
	if u == nil || len(u.Snapshot.Pools) != 1 {
		t.Fatal("Raydium state missing")
	}
	p := u.Snapshot.Pools[0]
	s := p.RaydiumCPMM
	if s == nil || s.Programdata != domain.RaydiumProgramData || s.CreatorFees0 != 307 || s.CreatorFees1 != 311 || s.BankSlot != u.Snapshot.Reference.Block.Number {
		t.Fatal("Raydium identity/fees/bank lost")
	}
	if e = u.Snapshot.Validate("chain-parser-rust", 1); e != nil {
		t.Fatal(e)
	}
}

func TestIndependentOrcaQ64TickArrayProtocWire(t *testing.T) {
	raw, e := os.ReadFile("../../test/contracts/orca-frames.json")
	if e != nil {
		t.Fatal(e)
	}
	var frames []Frame
	if e = json.Unmarshal(raw, &frames); e != nil {
		t.Fatal(e)
	}
	a := NewAssembler(1 << 20)
	var u *Unit
	for _, f := range frames {
		u, e = a.Push(f)
		if e != nil {
			t.Fatal(e)
		}
	}
	if u == nil || len(u.Snapshot.Pools) != 1 {
		t.Fatal("missing Orca")
	}
	p := u.Snapshot.Pools[0]
	s := p.OrcaWhirlpool
	if s == nil || s.SqrtPriceX64 != "18446744073709551616" || s.Programdata != domain.OrcaProgramData || s.TickArrays[0].Ticks[0].LiquidityNet != "10000000000" {
		t.Fatal("Orca q64/ticks lost")
	}
	if e = u.Snapshot.Validate("chain-parser-rust", 1); e != nil {
		t.Fatal(e)
	}
}

func TestIndependentRayCLMMBitmapAndObservationProtocWire(t *testing.T) {
	raw, e := os.ReadFile("../../test/contracts/rayclmm-frames.json")
	if e != nil {
		t.Fatal(e)
	}
	var frames []Frame
	if e = json.Unmarshal(raw, &frames); e != nil {
		t.Fatal(e)
	}
	a := NewAssembler(1 << 20)
	var u *Unit
	for _, f := range frames {
		u, e = a.Push(f)
		if e != nil {
			t.Fatal(e)
		}
	}
	if u == nil || len(u.Snapshot.Pools) != 1 {
		t.Fatal("missing CLMM")
	}
	s := u.Snapshot.Pools[0].RaydiumCLMM
	if s == nil || len(s.Bitmap) != 16 || len(s.Observations) != 100 || s.Bitmap[7] != (uint64(7)<<61) || s.TickArrays[2].Ticks[0].LiquidityNet != "-1000000000" {
		t.Fatal("CLMM proof lost")
	}
	if e = u.Snapshot.Validate("chain-parser-rust", 1); e != nil {
		t.Fatal(e)
	}
	for _, mode := range []string{"bump", "array"} {
		encoded, e := domain.SnapshotToProto(u.Snapshot)
		if e != nil {
			t.Fatal(e)
		}
		state := encoded.Pools[0].RaydiumClmm
		if mode == "bump" {
			state.PoolBump ^= 1
		} else {
			state.TickArrays[0].Address = domain.OrcaProgramData
		}
		if _, e = domain.SnapshotFromProto(encoded); e == nil {
			t.Fatal("forged PDA admitted from protobuf", mode)
		}
	}

}

func TestIndependentRayCLMMTokenFeeProtocModes(t *testing.T) {
	raw, e := os.ReadFile("../../test/contracts/rayclmm-token-fee-frames.json")
	if e != nil {
		t.Fatal(e)
	}
	var vectors []struct {
		CollectFeeOn uint32  `json:"collect_fee_on"`
		Frames       []Frame `json:"frames"`
	}
	if e = json.Unmarshal(raw, &vectors); e != nil {
		t.Fatal(e)
	}
	if len(vectors) != 2 {
		t.Fatal("missing modes")
	}
	for _, v := range vectors {
		a := NewAssembler(1 << 20)
		var u *Unit
		for _, f := range v.Frames {
			u, e = a.Push(f)
			if e != nil {
				t.Fatal(e)
			}
		}
		if u == nil {
			t.Fatal("missing state")
		}
		p := u.Snapshot.Pools[0]
		if p.RaydiumCLMM.CollectFeeOn != v.CollectFeeOn {
			t.Fatal("fee mode lost")
		}
		if e = u.Snapshot.Validate("chain-parser-rust", 1); e != nil {
			t.Fatal(e)
		}
		for _, mode := range []uint32{0, 3, 255} {
			w, e := domain.SnapshotToProto(u.Snapshot)
			if e != nil {
				t.Fatal(e)
			}
			w.Pools[0].RaydiumClmm.CollectFeeOn = mode
			if _, e = domain.SnapshotFromProto(w); e == nil {
				t.Fatal("invalid fee mode admitted", mode)
			}
		}
		w, e := domain.SnapshotToProto(u.Snapshot)
		if e != nil {
			t.Fatal(e)
		}
		w.Pools[0].Protocol = "raydium-clmm-static"
		w.Pools[0].AdapterVersion = "raydium-clmm/6d7a0f82-spl-static-1"
		if _, e = domain.SnapshotFromProto(w); e == nil {
			t.Fatal("old profile admitted token fee")
		}
	}
}

func TestIndependentRayCLMMExtensionProtocWordsAndAdmission(t *testing.T) {
	raw, e := os.ReadFile("../../test/contracts/rayclmm-bitmap-frames.json")
	if e != nil {
		t.Fatal(e)
	}
	var vectors []struct {
		CollectFeeOn uint32  `json:"collect_fee_on"`
		Frames       []Frame `json:"frames"`
	}
	if e = json.Unmarshal(raw, &vectors); e != nil {
		t.Fatal(e)
	}
	if len(vectors) != 2 {
		t.Fatal("missingbitmapvectors")
	}
	for _, v := range vectors {
		a := NewAssembler(1 << 20)
		var u *Unit
		for _, f := range v.Frames {
			u, e = a.Push(f)
			if e != nil {
				t.Fatal(e)
			}
		}
		if u == nil {
			t.Fatal("missingstate")
		}
		s := u.Snapshot.Pools[0].RaydiumCLMM
		if s.BitmapExtension == nil || s.BitmapExtension.Positive[111] != uint64(1)<<63 || s.BitmapExtension.Negative[7] != (uint64(1)<<63)|1 {
			t.Fatal("extensionhighbitslost")
		}
		if e = u.Snapshot.Validate("chain-parser-rust", 1); e != nil {
			t.Fatal(e)
		}
		for _, mode := range []string{"missing", "width", "pda", "profile"} {
			w, e := domain.SnapshotToProto(u.Snapshot)
			if e != nil {
				t.Fatal(e)
			}
			p := w.Pools[0]
			switch mode {
			case "missing":
				p.RaydiumClmm.BitmapExtension = nil
			case "width":
				p.RaydiumClmm.BitmapExtension.Negative = p.RaydiumClmm.BitmapExtension.Negative[:111]
			case "pda":
				p.RaydiumClmm.BitmapExtension.Address = domain.OrcaProgramData
			case "profile":
				p.Protocol = "raydium-clmm-token-fee"
				p.AdapterVersion = "raydium-clmm/6d7a0f82-spl-token-fee-1"
			}
			if _, e = domain.SnapshotFromProto(w); e == nil {
				t.Fatal("unsafe extension admission", mode)
			}
		}
	}
}

func TestIndependentRayCLMMCustomSeedProtocIdentity(t *testing.T) {
	raw, e := os.ReadFile("../../test/contracts/rayclmm-seed-frames.json")
	if e != nil {
		t.Fatal(e)
	}
	var vectors []struct {
		SeedIndex uint32  `json:"seed_index"`
		Frames    []Frame `json:"frames"`
	}
	if e = json.Unmarshal(raw, &vectors); e != nil {
		t.Fatal(e)
	}
	if len(vectors) != 3 {
		t.Fatal("missingseeds")
	}
	for _, v := range vectors {
		a := NewAssembler(1 << 20)
		var u *Unit
		for _, f := range v.Frames {
			u, e = a.Push(f)
			if e != nil {
				t.Fatal(e)
			}
		}
		if u == nil || u.Snapshot.Pools[0].RaydiumCLMM.SeedIndex != v.SeedIndex {
			t.Fatal("seedlost")
		}
		if e = u.Snapshot.Validate("chain-parser-rust", 1); e != nil {
			t.Fatal(e)
		}
		for _, mode := range []string{"zero", "width", "different-seed", "legacy", "missing-extension"} {
			w, e := domain.SnapshotToProto(u.Snapshot)
			if e != nil {
				t.Fatal(e)
			}
			p := w.Pools[0]
			switch mode {
			case "zero":
				p.RaydiumClmm.SeedIndex = 0
			case "width":
				p.RaydiumClmm.SeedIndex = 65536
			case "different-seed":
				p.RaydiumClmm.SeedIndex ^= 1
			case "legacy":
				p.Protocol = "raydium-clmm-bitmap"
				p.AdapterVersion = "raydium-clmm/6d7a0f82-spl-bitmap-1"
			case "missing-extension":
				p.RaydiumClmm.BitmapExtension = nil
			}
			if _, e = domain.SnapshotFromProto(w); e == nil {
				t.Fatal("unsafe seedidentity", mode)
			}
		}
	}
}

func TestIndependentRayCLMMDynamicProtocParametersAndAdmission(t *testing.T) {
	raw, e := os.ReadFile("../../test/contracts/rayclmm-dynamic-frames.json")
	if e != nil {
		t.Fatal(e)
	}
	var vectors []struct {
		SeedIndex uint32  `json:"seed_index"`
		Frames    []Frame `json:"frames"`
	}
	if e = json.Unmarshal(raw, &vectors); e != nil {
		t.Fatal(e)
	}
	if len(vectors) != 3 {
		t.Fatal("missingvectors")
	}
	for _, v := range vectors {
		a := NewAssembler(1 << 20)
		var u *Unit
		for _, f := range v.Frames {
			u, e = a.Push(f)
			if e != nil {
				t.Fatal(e)
			}
		}
		if u == nil {
			t.Fatal("missingdynamic")
		}
		d := u.Snapshot.Pools[0].RaydiumCLMM.DynamicFee
		if d == nil || d.TickSpacingIndexReference != -7 || d.VolatilityAccumulator != 30000 || d.LastUpdateTimestamp != u.Snapshot.Pools[0].RaydiumCLMM.BankUnixTimestamp {
			t.Fatal("dynamicstatelost")
		}
		if e = u.Snapshot.Validate("chain-parser-rust", 1); e != nil {
			t.Fatal(e)
		}
		for _, mode := range []string{"missing", "filterwidth", "accumulator-over-cap", "oldprofile"} {
			w, e := domain.SnapshotToProto(u.Snapshot)
			if e != nil {
				t.Fatal(e)
			}
			p := w.Pools[0]
			switch mode {
			case "missing":
				p.RaydiumClmm.DynamicFee = nil
			case "filterwidth":
				p.RaydiumClmm.DynamicFee.FilterPeriod = 65536
			case "accumulator-over-cap":
				fee := p.RaydiumClmm.DynamicFee
				fee.VolatilityAccumulator = fee.MaxVolatilityAccumulator + 1
			case "oldprofile":
				p.Protocol = "raydium-clmm-custom-seed"
				p.AdapterVersion = "raydium-clmm/6d7a0f82-spl-custom-seed-1"
			}
			if _, e = domain.SnapshotFromProto(w); e == nil {
				t.Fatal("invaliddynamicadmission", mode)
			}
		}
	}
}

func TestIndependentWeightedProtocolWireProof(t *testing.T) {
	raw, e := os.ReadFile("../../test/contracts/weighted-frames.json")
	if e != nil {
		t.Fatal(e)
	}
	var frames []Frame
	if e = json.Unmarshal(raw, &frames); e != nil {
		t.Fatal(e)
	}
	a := NewAssembler(1 << 20)
	var unit *Unit
	for _, f := range frames {
		unit, e = a.Push(f)
		if e != nil {
			t.Fatal(e)
		}
	}
	if unit == nil || len(unit.Snapshot.Pools) != 3 {
		t.Fatal("missing stable scopes")
	}
	for _, p := range unit.Snapshot.Pools {
		if p.Weighted == nil || p.Weighted.Weight0 != "500000000000000000" || p.Stable != nil || p.Validate() != nil {
			t.Fatal("weighted field27 lost", p)
		}
	}
}

func TestIndependentWeightedStaticProtocolWireProof(t *testing.T) {
	raw, e := os.ReadFile("../../test/contracts/weighted-static-frames.json")
	if e != nil {
		t.Fatal(e)
	}
	var frames []Frame
	if e = json.Unmarshal(raw, &frames); e != nil {
		t.Fatal(e)
	}
	a := NewAssembler(1 << 20)
	var unit *Unit
	for _, f := range frames {
		unit, e = a.Push(f)
		if e != nil {
			t.Fatal(e)
		}
	}
	if unit == nil || len(unit.Snapshot.Pools) != 6 {
		t.Fatal("missing stable scopes")
	}
	versions := map[string]bool{}
	for _, p := range unit.Snapshot.Pools {
		versions[p.AdapterVersion] = true
	}
	adapters := []string{}
	for version := range versions {
		adapters = append(adapters, version)
	}
	sort.Strings(adapters)
	expected, e := domain.Hash(adapters)
	if e != nil || expected != unit.Snapshot.Reference.AdapterSetHash {
		t.Fatal("noncanonical adapter-set identity", expected, unit.Snapshot.Reference.AdapterSetHash, e)
	}
	for _, p := range unit.Snapshot.Pools {
		if p.Weighted == nil || p.Protocol != "balancer-v2-weighted2-static" || p.Stable != nil || p.Validate() != nil {
			t.Fatal("weighted field27 lost", p)
		}
	}
}
