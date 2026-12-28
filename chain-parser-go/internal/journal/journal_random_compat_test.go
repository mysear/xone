package journal

import (
	"bytes"
	"encoding/base64"
	"encoding/hex"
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
)

type journalCompatVector struct {
	Kind       string   `json:"kind"`
	WireBase64 []string `json:"wire_base64"`
	Expected   Unit     `json:"expected"`
}

// journalCase is intentionally made from the checked-in baseline.  Keeping the
// source deterministic makes failures reproducible across the Go and Rust
// consumers while still exercising the protobuf wire rather than JSON.
func journalCase(t *testing.T, seq uint64, kind string, sourceBytes int) Unit {
	t.Helper()
	s := fixture(t)
	s.Reference.JournalSeq = seq
	s.Source = strings.Repeat("j", sourceBytes)
	return Unit{Kind: kind, Snapshot: s}
}

func randomHex(rng *rand.Rand, n int) string {
	b := make([]byte, n)
	if _, err := rng.Read(b); err != nil {
		panic(err)
	}
	if n > 0 && b[0] == 0 {
		b[0] = 1
	}
	return hex.EncodeToString(b)
}

func randomAddress(rng *rand.Rand) string { return "0x" + randomHex(rng, 20) }

func randomAmount(rng *rand.Rand, bits int) domain.Amount {
	if rng.Intn(8) == 0 {
		return "0"
	}
	if bits >= 200 && rng.Intn(3) == 0 {
		return "115792089237316195423570985008687907853269984665640564039457584007913129639935"
	}
	n := new(big.Int).Rand(rng, new(big.Int).Lsh(big.NewInt(1), uint(bits)))
	if n.Sign() == 0 {
		n.SetInt64(1)
	}
	return domain.Amount(n.String())
}

func randomUint128(rng *rand.Rand, includeMax bool) domain.Amount {
	if includeMax && rng.Intn(4) == 0 {
		return "340282366920938463463374607431768211455"
	}
	if rng.Intn(12) == 0 {
		return "0"
	}
	if rng.Intn(12) == 0 {
		return "1"
	}
	bits := 1 + rng.Intn(101)
	n := new(big.Int).Rand(rng, new(big.Int).Lsh(big.NewInt(1), uint(bits)))
	if n.Sign() == 0 {
		n.SetInt64(1)
	}
	return domain.Amount(n.String())
}

func tickQFor(tick, spacing int32) int64 { return int64(tick) / int64(spacing) }

func randomV3State(rng *rand.Rand, spacingHint int32) *domain.V3State {
	spacings := []int32{1, 10, 60, 200}
	spacing := spacings[rng.Intn(len(spacings))]
	if spacingHint >= 0 {
		spacing = spacings[spacingHint%int32(len(spacings))]
	}
	// Keep the fee in the usual production tiers for the selected spacing.
	minCompressed := int64(domain.MinV3Tick) / int64(spacing)
	maxCompressed := int64(domain.MaxV3Tick) / int64(spacing)
	// Shared endpoints produce between two and eight distinct initialized ticks,
	// including both odd and even cardinalities.
	tickTarget := 2 + rng.Intn(7)
	endpointSet := map[int64]bool{}
	for len(endpointSet) < tickTarget {
		// The broad compressed range exercises negative bitmap words while keeping
		// the contiguous bitmap window below the production 33-word limit.
		q := int64(rng.Intn(6001) - 3000)
		if q < minCompressed {
			q = minCompressed
		}
		if q > maxCompressed {
			q = maxCompressed
		}
		endpointSet[q] = true
	}
	endpoints := make([]int64, 0, len(endpointSet))
	for q := range endpointSet {
		endpoints = append(endpoints, q)
	}
	sort.Slice(endpoints, func(i, j int) bool { return endpoints[i] < endpoints[j] })
	if len(endpoints) < 2 {
		endpoints = []int64{-1, 1}
	}
	gross := map[int64]*big.Int{}
	net := map[int64]*big.Int{}
	for i := 0; i+1 < len(endpoints); i++ {
		lower, upper := endpoints[i], endpoints[i+1]
		if lower >= upper {
			continue
		}
		liq, _ := new(big.Int).SetString(string(randomUint128(rng, false)), 10)
		if liq.Sign() == 0 {
			liq.SetInt64(1)
		}
		for _, q := range []int64{lower, upper} {
			if gross[q] == nil {
				gross[q], net[q] = new(big.Int), new(big.Int)
			}
			gross[q].Add(gross[q], liq)
		}
		net[lower].Add(net[lower], liq)
		net[upper].Sub(net[upper], liq)
	}
	if rng.Intn(2) == 0 && len(gross) < 8 {
		for {
			q := int64(rng.Intn(6001) - 3000)
			if gross[q] == nil {
				gross[q], net[q] = big.NewInt(1), big.NewInt(0)
				break
			}
		}
	}
	if len(gross) < 2 {
		panic("random V3 state produced fewer than two initialized ticks")
	}
	tickQs := make([]int64, 0, len(gross))
	for q := range gross {
		tickQs = append(tickQs, q)
	}
	sort.Slice(tickQs, func(i, j int) bool { return tickQs[i] < tickQs[j] })
	loQ, hiQ := tickQs[0], tickQs[len(tickQs)-1]
	currentQ := loQ + int64(rng.Intn(int(hiQ-loQ+1)))
	current := int32(currentQ * int64(spacing))
	switch rng.Intn(4) {
	case 0: // below all initialized ticks, still proven by the bitmap window
		current = int32(loQ*int64(spacing) - 1)
	case 1: // above all initialized ticks
		current = int32(hiQ*int64(spacing) + 1)
	case 2: // exactly on an initialized boundary
		current = int32(tickQs[rng.Intn(len(tickQs))] * int64(spacing))
	default: // strictly inside an interval when possible
		if hiQ > loQ+1 {
			current = int32((loQ + (hiQ-loQ)/2) * int64(spacing))
		}
	}
	if current < domain.MinV3Tick {
		current = domain.MinV3Tick
	}
	if current >= domain.MaxV3Tick {
		current = domain.MaxV3Tick - 1
	}
	price, err := domain.SqrtRatioAtTick(current)
	if err != nil {
		panic(err)
	}
	ticks := make([]domain.V3Tick, 0, len(tickQs))
	words := map[int32]*big.Int{}
	for _, q := range tickQs {
		t := int32(q * int64(spacing))
		ticks = append(ticks, domain.V3Tick{Tick: t, LiquidityGross: domain.Amount(gross[q].String()), LiquidityNet: net[q].String()})
		w, bit := int32(q>>8), int(q&255)
		if words[w] == nil {
			words[w] = new(big.Int)
		}
		words[w].SetBit(words[w], bit, 1)
	}
	minWord, maxWord := int32(loQ>>8), int32(hiQ>>8)
	tickWords := make([]domain.V3BitmapWord, 0, maxWord-minWord+1)
	for w := minWord; w <= maxWord; w++ {
		bitmap := words[w]
		if bitmap == nil {
			bitmap = new(big.Int)
		}
		tickWords = append(tickWords, domain.V3BitmapWord{WordPos: w, Bitmap: domain.Amount(bitmap.String())})
	}
	active := new(big.Int)
	for _, tick := range ticks {
		if tick.Tick <= current {
			active.Add(active, new(big.Int).Set(net[tickQFor(tick.Tick, spacing)]))
		}
	}
	if active.Sign() < 0 {
		active.SetInt64(0)
	}
	return &domain.V3State{Factory: randomAddress(rng), CodeSHA256: randomHex(rng, 32), SqrtPriceX96: domain.Amount(price.String()), Tick: current, Liquidity: domain.Amount(active.String()), TickSpacing: spacing, MaxSteps: 512, TickWords: tickWords, Ticks: ticks, FeeProtocol: 0}
}

func randomPool(rng *rand.Rand, block domain.BlockRef, wantV3 bool) domain.Pool {
	token0, token1 := randomAddress(rng), randomAddress(rng)
	if token1 < token0 {
		token0, token1 = token1, token0
	}
	id := randomAddress(rng)
	if wantV3 {
		v3 := randomV3State(rng, int32(block.Number%4))
		fees := map[int32]uint64{1: 500, 10: 3000, 60: 3000, 200: 10000}
		return domain.Pool{ChainKey: block.ChainKey, PoolID: id, Protocol: "uniswap-v3", Token0: token0, Token1: token1, Reserve0: "0", Reserve1: "0", FeeNumerator: fees[v3.TickSpacing], FeeDenominator: 1000000, AdapterVersion: "uniswap-v3/core-1", TokenBehavior: "standard", V3: v3}
	}
	r0, r1 := randomAmount(rng, 112), randomAmount(rng, 112)
	if r0 == "0" {
		r0 = "1"
	}
	if r1 == "0" {
		r1 = "1"
	}
	return domain.Pool{ChainKey: block.ChainKey, PoolID: id, Protocol: domain.V2CompleteProtocol, Token0: token0, Token1: token1, Reserve0: r0, Reserve1: r1, FeeNumerator: 3, FeeDenominator: 1000, AdapterVersion: domain.V2CompleteAdapterVersion, TokenBehavior: "standard", V2: &domain.V2State{Factory: "0x" + strings.Repeat("11", 20), CodeSHA256: domain.V2CompletePairCodeSHA256, Swap: &domain.V2SwapState{RawBalance0: r0, RawBalance1: r1, BlockTimestampLast: uint32(block.TimestampMS / 1000), Price0CumulativeLast: "0", Price1CumulativeLast: "0", Unlocked: true, FactoryCodeSHA256: domain.V2CompleteFactoryCodeSHA256, BankBlockNumber: block.Number, BankBlockHash: block.Hash, BankUnixTimestamp: block.TimestampMS / 1000}}}
}

func randomFacts(rng *rand.Rand, kind string, snapshot domain.Snapshot, force bool) *domain.FactBatch {
	if kind != "BLOCK_COMMIT" && kind != "REORG_COMMIT" {
		return nil
	}
	v2, v3 := -1, -1
	for i, p := range snapshot.Pools {
		if p.V2 != nil && v2 < 0 {
			v2 = i
		}
		if p.V3 != nil && v3 < 0 {
			v3 = i
		}
	}
	if v2 < 0 || v3 < 0 {
		return &domain.FactBatch{SchemaVersion: 1, DecoderVersion: domain.NativeUniswapV3SwapDecoder + domain.PairLiquidityDecoderSuffix + domain.CLLiquidityDecoderSuffix, Blocks: []domain.FactBlock{{Block: snapshot.Reference.Block, Swaps: []domain.SwapFact{}, Liquidity: []domain.LiquidityFact{}}}, RevertedBlocks: []domain.BlockRef{}}
	}
	b, pair, cl := snapshot.Reference.Block, snapshot.Pools[v2], snapshot.Pools[v3]
	tx := "0x" + randomHex(rng, 32)
	nonzero := func() domain.Amount {
		for {
			a := randomAmount(rng, 256)
			if a != "0" {
				return a
			}
		}
	}
	randomPosition := func(spacing int32) *domain.ConcentratedLiquidityChange {
		var lower, upper int32
		switch rng.Intn(3) {
		case 0:
			lower = int32(-4000 + rng.Intn(2000))
			upper = lower + 1 + int32(rng.Intn(2000))
			if upper >= 0 {
				upper = -1
			}
		case 1:
			lower, upper = int32(-1-rng.Intn(4000)), int32(1+rng.Intn(4000))
		default:
			lower = int32(1 + rng.Intn(4000))
			upper = lower + 1 + int32(rng.Intn(3000))
		}
		if upper <= lower {
			upper = lower + 1
		}
		lower = (lower / spacing) * spacing
		upper = (upper / spacing) * spacing
		if lower == 0 {
			lower = -spacing
		}
		if upper <= lower {
			upper = lower + spacing
		}
		return &domain.ConcentratedLiquidityChange{Owner: randomAddress(rng), TickLower: lower, TickUpper: upper, Liquidity: randomUint128(rng, true)}
	}
	makeLiquidity := func(pool domain.Pool, eventKind string, log uint64) domain.LiquidityFact {
		fact := domain.LiquidityFact{EventID: domain.SwapEventID(b, 0, log), TxHash: tx, LogIndex: log, PoolID: pool.PoolID, Token0: pool.Token0, Token1: pool.Token1, Kind: eventKind, AmountUnit: domain.TokenAtomAmountUnit, Amount0: randomAmount(rng, 256), Amount1: randomAmount(rng, 256), Sender: randomAddress(rng)}
		if pool.V3 != nil {
			fact.Concentrated = randomPosition(pool.V3.TickSpacing)
			if eventKind == "BURN" {
				fact.Sender = ""
			}
		} else if eventKind == "BURN" {
			fact.Recipient = randomAddress(rng)
		}
		return fact
	}
	eventCount := rng.Intn(7)
	if force {
		eventCount = 6
	}
	liquidity := make([]domain.LiquidityFact, 0, eventCount)
	log := uint64(1)
	for i := 0; i < eventCount; i++ {
		log += uint64(1 + rng.Intn(7))
		if i == eventCount-1 {
			liquidity = append(liquidity, domain.LiquidityFact{EventID: domain.SwapEventID(b, 0, log), TxHash: tx, LogIndex: log, PoolID: pair.PoolID, Token0: pair.Token0, Token1: pair.Token1, Kind: "SYNC", AmountUnit: domain.TokenAtomAmountUnit, Amount0: pair.Reserve0, Amount1: pair.Reserve1})
			continue
		}
		pool := pair
		if rng.Intn(2) == 1 {
			pool = cl
		}
		liquidity = append(liquidity, makeLiquidity(pool, []string{"MINT", "BURN"}[rng.Intn(2)], log))
	}
	if len(liquidity) == 0 {
		liquidity = nil
	}
	swaps := []domain.SwapFact{}
	for direction := 0; direction < 2; direction++ {
		log += uint64(1 + rng.Intn(7))
		pool := pair
		if rng.Intn(2) == 1 {
			pool = cl
		}
		a0in, a1in, a0out, a1out := domain.Amount("0"), domain.Amount("0"), domain.Amount("0"), domain.Amount("0")
		if direction == 0 {
			a0in, a1out = nonzero(), nonzero()
		} else {
			a1in, a0out = nonzero(), nonzero()
		}
		swaps = append(swaps, domain.SwapFact{EventID: domain.SwapEventID(b, 0, log), TxHash: tx, LogIndex: log, PoolID: pool.PoolID, Token0: pool.Token0, Token1: pool.Token1, Amount0In: a0in, Amount1In: a1in, Amount0Out: a0out, Amount1Out: a1out})
	}
	facts := &domain.FactBatch{SchemaVersion: 1, DecoderVersion: domain.NativeUniswapV3SwapDecoder + domain.PairLiquidityDecoderSuffix + domain.CLLiquidityDecoderSuffix, Blocks: []domain.FactBlock{{Block: b, Swaps: swaps, Liquidity: liquidity}}, RevertedBlocks: []domain.BlockRef{}}
	if kind == "REORG_COMMIT" {
		n := 1 + rng.Intn(3)
		reverted := make([]domain.BlockRef, n)
		prev := b.ParentHash
		chain := make([]domain.BlockRef, n)
		for i := 0; i < n; i++ {
			chain[i] = domain.BlockRef{ChainKey: b.ChainKey, Number: b.Number + uint64(i), Hash: "0x" + randomHex(rng, 32), ParentHash: prev, TimestampMS: b.TimestampMS + uint64(i)*1000}
			prev = chain[i].Hash
		}
		for i := range chain {
			reverted[n-1-i] = chain[i]
		}
		facts.RevertedBlocks = reverted
	}
	return facts
}

func journalRandomUnit(t *testing.T, rng *rand.Rand, seq uint64, kind string) Unit {
	t.Helper()
	block := domain.BlockRef{ChainKey: "evm:1", Number: uint64(1000 + rng.Intn(1000000)), Hash: "0x" + randomHex(rng, 32), ParentHash: "0x" + randomHex(rng, 32), TimestampMS: uint64(1700000000+rng.Intn(1000000)) * 1000}
	count := 1 + rng.Intn(4)
	if (kind == "BLOCK_COMMIT" || kind == "REORG_COMMIT") && count < 2 {
		count = 2
	}
	if seq%4 < 2 {
		count = 2 + rng.Intn(3)
	}
	pools := make([]domain.Pool, 0, count)
	for i := 0; i < count; i++ {
		v3 := rng.Intn(2) == 1
		if (kind == "BLOCK_COMMIT" || kind == "REORG_COMMIT" || seq%4 == 0) && i < 2 {
			v3 = i == 1
		}
		if kind != "BLOCK_COMMIT" && kind != "REORG_COMMIT" && seq%4 == 1 && i < 2 {
			v3 = i == 0
		}
		pools = append(pools, randomPool(rng, block, v3))
	}
	versions := make([]string, 0, len(pools))
	for _, p := range pools {
		versions = append(versions, p.AdapterVersion)
	}
	sort.Strings(versions)
	adapterHash, _ := domain.Hash(versions)
	scope, _ := domain.ScopeHash(pools)
	snapshot := domain.Snapshot{Reference: domain.SnapshotRef{Block: block, CanonicalEpoch: 1 + uint64(rng.Intn(100)), JournalSeq: seq, SchemaVersion: 1, AdapterSetHash: adapterHash, OnlineGeneration: 1 + uint64(rng.Intn(20)), ScopeHash: scope, WriterEpoch: 1 + uint64(rng.Intn(20)), OwnerService: "compat-test", OwnerAssignmentVersion: 1}, Pools: pools, Source: []string{"", "随机源 \"quoted\" \\ 😀", "Δέλτα/路径\n"}[rng.Intn(3)], HistoryGaps: []domain.Gap{}}
	for i := 0; i < rng.Intn(4); i++ {
		snapshot.HistoryGaps = append(snapshot.HistoryGaps, domain.Gap{From: uint64(i*3 + 1), To: uint64(i*3 + 2), Reason: fmt.Sprintf("缺口-%d \\\"x\\\"", i)})
	}
	return Unit{Kind: kind, Snapshot: snapshot, NormalizedFacts: randomFacts(rng, kind, snapshot, seq%5 == 0)}
}

func pushAll(t *testing.T, frames []Frame) *Unit {
	t.Helper()
	a := NewAssembler(8 << 20)
	var got *Unit
	for _, f := range frames {
		var err error
		got, err = a.Push(f)
		if err != nil {
			t.Fatalf("push %s/%d: %v", f.Kind, f.ChunkIndex, err)
		}
	}
	return got
}

func decodeWireFrames(t *testing.T, vector journalCompatVector) *Unit {
	t.Helper()
	a := NewAssembler(8 << 20)
	var got *Unit
	for i, encoded := range vector.WireBase64 {
		wire, err := base64.StdEncoding.DecodeString(encoded)
		if err != nil {
			t.Fatalf("decode base64 %s/%d: %v", vector.Kind, i, err)
		}
		frame, err := DecodeFrame(wire)
		if err != nil {
			t.Fatalf("decode wire %s/%d: %v", vector.Kind, i, err)
		}
		reencoded, err := EncodeFrame(frame)
		if err != nil || !bytes.Equal(reencoded, wire) {
			t.Fatalf("wire re-encode mismatch %s/%d: %v", vector.Kind, i, err)
		}
		got, err = a.Push(frame)
		if err != nil {
			t.Fatalf("assemble wire %s/%d: %v", vector.Kind, i, err)
		}
	}
	if got == nil || !reflect.DeepEqual(*got, vector.Expected) {
		t.Fatalf("decoded %s differs from expected unit", vector.Kind)
	}
	return got
}

func assertJournalFixtureCoverage(t *testing.T, vectors []journalCompatVector, label string) {
	t.Helper()
	v2Pools, v3Pools := map[string]bool{}, map[string]bool{}
	spacings := map[int32]bool{}
	seen := map[string]bool{
		"v2": false, "v3": false, "negative_tick": false, "positive_liquidity_net": false,
		"negative_liquidity_net": false, "swap": false, "v2_mint": false, "v2_burn": false,
		"v2_sync": false, "v3_mint": false, "v3_burn": false, "reverted": false,
		"history_gap": false, "source_empty": false, "source_nonempty": false, "max": false,
		"nonstandard_tick": false, "non01_amount": false, "max_liquidity": false,
	}
	for _, vector := range vectors {
		u := vector.Expected
		if u.Snapshot.Source == "" {
			seen["source_empty"] = true
		} else {
			seen["source_nonempty"] = true
		}
		if len(u.Snapshot.HistoryGaps) > 0 {
			seen["history_gap"] = true
		}
		for _, p := range u.Snapshot.Pools {
			if p.V2 != nil {
				seen["v2"] = true
				v2Pools[p.PoolID] = true
			}
			if p.V3 != nil {
				seen["v3"] = true
				spacings[p.V3.TickSpacing] = true
				v3Pools[p.PoolID] = true
				if p.V3.Tick < 0 {
					seen["negative_tick"] = true
				}
				for _, tick := range p.V3.Ticks {
					if tick.Tick != -60 && tick.Tick != 60 && tick.Tick != -120 && tick.Tick != 120 {
						seen["nonstandard_tick"] = true
					}
					if strings.HasPrefix(tick.LiquidityNet, "-") {
						seen["negative_liquidity_net"] = true
					}
					if !strings.HasPrefix(tick.LiquidityNet, "-") && tick.LiquidityNet != "0" {
						seen["positive_liquidity_net"] = true
					}
				}
			}
		}
		if u.NormalizedFacts == nil {
			continue
		}
		if len(u.NormalizedFacts.RevertedBlocks) > 0 {
			seen["reverted"] = true
		}
		for _, block := range u.NormalizedFacts.Blocks {
			if len(block.Swaps) > 0 {
				seen["swap"] = true
			}
			for _, swap := range block.Swaps {
				for _, amount := range []domain.Amount{swap.Amount0In, swap.Amount1In, swap.Amount0Out, swap.Amount1Out} {
					if amount != "0" && amount != "1" {
						seen["non01_amount"] = true
					}
					if amount == "115792089237316195423570985008687907853269984665640564039457584007913129639935" {
						seen["max"] = true
					}
				}
			}
			for _, fact := range block.Liquidity {
				if fact.Amount0 != "0" && fact.Amount0 != "1" || fact.Amount1 != "0" && fact.Amount1 != "1" {
					seen["non01_amount"] = true
				}
				if fact.Concentrated != nil && fact.Concentrated.Liquidity == "340282366920938463463374607431768211455" {
					seen["max_liquidity"] = true
				}
				switch {
				case v2Pools[fact.PoolID] && fact.Kind == "MINT":
					seen["v2_mint"] = true
				case v2Pools[fact.PoolID] && fact.Kind == "BURN":
					seen["v2_burn"] = true
				case v2Pools[fact.PoolID] && fact.Kind == "SYNC":
					seen["v2_sync"] = true
				case v3Pools[fact.PoolID] && fact.Kind == "MINT":
					seen["v3_mint"] = true
				case v3Pools[fact.PoolID] && fact.Kind == "BURN":
					seen["v3_burn"] = true
				}
			}
		}
	}
	for feature, present := range seen {
		if !present {
			t.Fatalf("%s fixture lacks coverage feature %s", label, feature)
		}
	}
	if len(spacings) < 2 {
		t.Fatalf("%s fixture has only %d V3 spacings", label, len(spacings))
	}
}

func TestJournalRandomCompatibilityAndChunkBoundaries(t *testing.T) {
	rng := rand.New(rand.NewSource(0x584f4e45))
	kinds := []string{"ONLINE_BASELINE_COMMIT", "BLOCK_COMMIT", "REORG_BEGIN", "REORG_COMMIT", "ONLINE_SCOPE_REVOKED"}
	seen := make(map[string]int, len(kinds))
	for i := 0; i < 30; i++ {
		kind := kinds[rng.Intn(len(kinds))]
		seen[kind]++
		// The payload is deliberately larger than the minimum chunk size.  The
		// three adjacent chunk sizes cover -1/0/+1 around the encoded payload.
		sourceBytes := 4096 + rng.Intn(1024)
		if i == 0 {
			sourceBytes = 0
		}
		u := journalRandomUnit(t, rng, uint64(i+1), kind)
		if i == 0 {
			u.Snapshot.Source = ""
		} else {
			u.Snapshot.Source += strings.Repeat("j", sourceBytes)
		}
		raw, err := EncodeUnit(u)
		if err != nil {
			t.Fatal(err)
		}
		for _, chunkBytes := range []int{len(raw) - 1, len(raw), len(raw) + 1} {
			if chunkBytes < 1024 {
				chunkBytes = 1024
			}
			frames, err := Encode(u, chunkBytes)
			if err != nil {
				t.Fatal(err)
			}
			got := pushAll(t, frames)
			if got == nil || !reflect.DeepEqual(*got, u) {
				t.Fatalf("lost case %d kind=%s at chunk size %d", i, kind, chunkBytes)
			}
			if i == 0 && got.Snapshot.Source != "" {
				t.Fatalf("empty optional source changed at case %d", i)
			}
			if again, err := EncodeUnit(*got); err != nil || !bytes.Equal(again, raw) {
				t.Fatalf("non-deterministic unit encoding at case %d: %v", i, err)
			}
			for _, frame := range frames {
				wire, err := EncodeFrame(frame)
				if err != nil {
					t.Fatal(err)
				}
				back, err := DecodeFrame(wire)
				if err != nil || back != frame {
					t.Fatalf("frame wire mismatch at case %d: %v", i, err)
				}
			}
		}
	}
	for _, kind := range kinds {
		if seen[kind] == 0 {
			t.Fatalf("random seed did not exercise %s", kind)
		}
	}
}

func TestJournalGeneratedUnitCoverageAndRoundTrip(t *testing.T) {
	rng := rand.New(rand.NewSource(0x6a6f7572))
	kinds := []string{"ONLINE_BASELINE_COMMIT", "BLOCK_COMMIT", "REORG_BEGIN", "REORG_COMMIT", "ONLINE_SCOPE_REVOKED"}
	seen := map[string]int{"v2": 0, "v3": 0, "negative_tick": 0, "swap": 0, "positive_net": 0, "reverted": 0, "gap": 0, "source_absent": 0, "source_present": 0, "max": 0, "zero": 0}
	spacingSeen := map[int32]int{}
	tickCountSeen := map[int]int{}
	tickValues, netValues := map[int32]bool{}, map[string]bool{}
	currentPosition := [4]int{}
	intervalPosition := [3]int{}
	amountValues := map[string]map[string]bool{}
	kindCounts := map[string]int{}
	for i := 0; i < 200; i++ {
		kind := kinds[rng.Intn(len(kinds))]
		u := journalRandomUnit(t, rng, uint64(20000+i), kind)
		raw, err := EncodeUnit(u)
		if err != nil {
			t.Fatalf("generated %d (%s): %v", i, kind, err)
		}
		back, err := DecodeUnit(raw)
		backRaw, backErr := EncodeUnit(back)
		if err != nil || backErr != nil || !reflect.DeepEqual(back, u) || !bytes.Equal(backRaw, raw) {
			t.Fatalf("generated %d kind=%s did not round-trip: decode=%v reencode=%v raw=%d back=%d", i, kind, err, backErr, len(raw), len(backRaw))
		}
		if u.Snapshot.Source == "" {
			seen["source_absent"]++
		} else {
			seen["source_present"]++
		}
		if len(u.Snapshot.HistoryGaps) > 0 {
			seen["gap"]++
		}
		if u.NormalizedFacts != nil {
			for _, b := range u.NormalizedFacts.Blocks {
				if len(b.Swaps) > 0 {
					seen["swap"]++
					kindCounts["SWAP"] += len(b.Swaps)
				}
				for _, s := range b.Swaps {
					for name, amount := range map[string]domain.Amount{"amount0_in": s.Amount0In, "amount1_in": s.Amount1In, "amount0_out": s.Amount0Out, "amount1_out": s.Amount1Out} {
						if amountValues["SWAP."+name] == nil {
							amountValues["SWAP."+name] = map[string]bool{}
						}
						amountValues["SWAP."+name][string(amount)] = true
					}
					if s.Amount0In == "0" || s.Amount1In == "0" || s.Amount0Out == "0" || s.Amount1Out == "0" {
						seen["zero"]++
					}
					if strings.Contains(string(s.Amount0In), "115792089") {
						seen["max"]++
					}
				}
				for _, f := range b.Liquidity {
					kindCounts[f.Kind]++
					for name, amount := range map[string]domain.Amount{"amount0": f.Amount0, "amount1": f.Amount1} {
						if amountValues[f.Kind+"."+name] == nil {
							amountValues[f.Kind+"."+name] = map[string]bool{}
						}
						amountValues[f.Kind+"."+name][string(amount)] = true
					}
					if f.Concentrated != nil {
						c := f.Concentrated
						switch {
						case c.TickUpper < 0:
							intervalPosition[0]++
						case c.TickLower < 0 && c.TickUpper >= 0:
							intervalPosition[1]++
						case c.TickLower > 0:
							intervalPosition[2]++
						}
					}
				}
			}
			if len(u.NormalizedFacts.RevertedBlocks) > 0 {
				seen["reverted"]++
			}
		}
		for _, p := range u.Snapshot.Pools {
			if p.V2 != nil {
				seen["v2"]++
			}
			if p.V3 != nil {
				spacingSeen[p.V3.TickSpacing]++
				tickCountSeen[len(p.V3.Ticks)]++
				for _, tick := range p.V3.Ticks {
					tickValues[tick.Tick] = true
					netValues[tick.LiquidityNet] = true
				}
				minTick, maxTick := p.V3.Ticks[0].Tick, p.V3.Ticks[len(p.V3.Ticks)-1].Tick
				switch {
				case p.V3.Tick < minTick:
					currentPosition[0]++
				case p.V3.Tick > maxTick:
					currentPosition[1]++
				case p.V3.Tick == minTick || p.V3.Tick == maxTick:
					currentPosition[3]++
				default:
					currentPosition[2]++
				}
				seen["v3"]++
				if p.V3.Tick < 0 {
					seen["negative_tick"]++
				}
				for _, tick := range p.V3.Ticks {
					if tick.Tick < 0 {
						seen["negative_tick"]++
					}
					if !strings.HasPrefix(tick.LiquidityNet, "-") && tick.LiquidityNet != "0" {
						seen["positive_net"]++
					}
				}
			}
		}
	}
	for feature, count := range seen {
		if count < 5 {
			t.Fatalf("generator feature %s only appeared %d times", feature, count)
		}
	}
	for _, spacing := range []int32{1, 10, 60, 200} {
		if spacingSeen[spacing] < 10 {
			t.Fatalf("spacing %d coverage only %d", spacing, spacingSeen[spacing])
		}
	}
	for ticks := 2; ticks <= 8; ticks++ {
		if tickCountSeen[ticks] < 3 {
			t.Fatalf("tick count %d coverage only %d", ticks, tickCountSeen[ticks])
		}
	}
	if len(tickValues) < 100 || len(netValues) < 100 {
		t.Fatalf("tick/net diversity too low ticks=%d net=%d", len(tickValues), len(netValues))
	}
	for i, count := range currentPosition {
		if count < 5 {
			t.Fatalf("current tick position %d only %d", i, count)
		}
	}
	for i, count := range intervalPosition {
		if count < 5 {
			t.Fatalf("V3 event interval position %d only %d", i, count)
		}
	}
	for _, kind := range []string{"MINT", "BURN", "SYNC"} {
		count := kindCounts[kind]
		if count < 20 {
			t.Fatalf("event kind %s only %d", kind, count)
		}
	}
	for field, values := range amountValues {
		if len(values) < 20 {
			t.Fatalf("event amount field %s only %d distinct values", field, len(values))
		}
	}
	t.Logf("coverage spacing=%v tick_counts=%v ticks=%d net=%d current=%v intervals=%v kinds=%v amounts=%v", spacingSeen, tickCountSeen, len(tickValues), len(netValues), currentPosition, intervalPosition, kindCounts, func() map[string]int {
		out := map[string]int{}
		for k, v := range amountValues {
			out[k] = len(v)
		}
		return out
	}())
}

func TestJournalCorruptionIsRejectedWithoutCommit(t *testing.T) {
	randomChunk := func(frames []Frame, rng *rand.Rand) int { return 1 + rng.Intn(len(frames)-3) }
	expectedError := map[string]string{
		"missing_chunk": "JOURNAL_CHUNK_SEQUENCE", "duplicate_chunk": "JOURNAL_CHUNK_SEQUENCE", "out_of_order": "JOURNAL_CHUNK_SEQUENCE", "wrong_sequence": "JOURNAL_CHUNK_SEQUENCE",
		"truncate": "JOURNAL_INCOMPLETE_COMMIT", "empty_chunk": "JOURNAL_CHUNK_SIZE", "flip_bit": "JOURNAL_PAYLOAD_CHECKSUM", "wrong_digest": "JOURNAL_PAYLOAD_CHECKSUM",
		"wrong_count": "JOURNAL_INCOMPLETE_COMMIT", "unknown_kind": "JOURNAL_FRAME_KIND", "old_generation": "JOURNAL_FRAME_IDENTITY", "oversized_length": "JOURNAL_FRAME_INVALID", "swap_records": "JOURNAL_FRAME_IDENTITY",
	}
	kinds := []string{"ONLINE_BASELINE_COMMIT", "BLOCK_COMMIT", "REORG_BEGIN", "REORG_COMMIT", "ONLINE_SCOPE_REVOKED"}
	type mutation struct {
		name string
		edit func([]Frame, []Frame, *rand.Rand) []Frame
	}
	mutations := []mutation{
		{"missing_chunk", func(a, _ []Frame, rng *rand.Rand) []Frame {
			i := randomChunk(a, rng)
			return append(a[:i], a[i+1:]...)
		}},
		{"duplicate_chunk", func(a, _ []Frame, rng *rand.Rand) []Frame { i := randomChunk(a, rng); a[i+1] = a[i]; return a }},
		{"out_of_order", func(a, _ []Frame, rng *rand.Rand) []Frame {
			i := 2 + rng.Intn(len(a)-3)
			a[i-1], a[i] = a[i], a[i-1]
			return a
		}},
		{"wrong_sequence", func(a, _ []Frame, rng *rand.Rand) []Frame {
			i := 2 + rng.Intn(len(a)-3)
			a[i].ChunkIndex = a[i-1].ChunkIndex
			return a
		}},
		{"truncate", func(a, _ []Frame, rng *rand.Rand) []Frame {
			i := randomChunk(a, rng)
			b, err := hex.DecodeString(a[i].DataHex)
			if err != nil || len(b) < 2 {
				panic("test chunk unexpectedly too small")
			}
			remove := 1 + rng.Intn(len(b)-2)
			a[i].DataHex = hex.EncodeToString(b[:len(b)-remove])
			return a
		}},
		{"empty_chunk", func(a, _ []Frame, rng *rand.Rand) []Frame { a[randomChunk(a, rng)].DataHex = ""; return a }},
		{"flip_bit", func(a, _ []Frame, rng *rand.Rand) []Frame {
			i := randomChunk(a, rng)
			b, err := hex.DecodeString(a[i].DataHex)
			if err != nil {
				panic(err)
			}
			b[rng.Intn(len(b))] ^= byte(1 << rng.Intn(8))
			a[i].DataHex = hex.EncodeToString(b)
			return a
		}},
		{"wrong_digest", func(a, _ []Frame, _ *rand.Rand) []Frame {
			for i := range a {
				a[i].PayloadSHA256 = strings.Repeat("0", 64)
			}
			return a
		}},
		{"wrong_count", func(a, _ []Frame, _ *rand.Rand) []Frame {
			for i := range a {
				a[i].ChunkCount++
			}
			return a
		}},
		{"unknown_kind", func(a, _ []Frame, rng *rand.Rand) []Frame { a[randomChunk(a, rng)].Kind = "NOT_A_FRAME"; return a }},
		{"old_generation", func(a, _ []Frame, rng *rand.Rand) []Frame {
			a[randomChunk(a, rng)].Reference.OnlineGeneration--
			return a
		}},
		{"oversized_length", func(a, _ []Frame, _ *rand.Rand) []Frame { a[0].PayloadBytes = uint64(8<<20) + 1; return a }},
		{"swap_records", func(a, b []Frame, rng *rand.Rand) []Frame {
			// A chunk from another unit must fail the identity check.
			i := randomChunk(a, rng)
			a[i] = b[i]
			return a
		}},
	}
	for _, m := range mutations {
		t.Run(m.name, func(t *testing.T) {
			rng := rand.New(rand.NewSource(0x51a7 + int64(len(m.name))))
			for n := 0; n < 30; n++ {
				chunkBytes := 1024 + rng.Intn(512)
				kind := kinds[rng.Intn(len(kinds))]
				firstUnit := journalRandomUnit(t, rng, uint64(100+n), kind)
				firstUnit.Snapshot.Source += strings.Repeat("j", 4096+rng.Intn(8192))
				first, err := Encode(firstUnit, chunkBytes)
				if err != nil {
					t.Fatal(err)
				}
				secondUnit := firstUnit
				secondUnit.Snapshot.Reference.JournalSeq = uint64(1000 + n)
				second, err := Encode(secondUnit, chunkBytes)
				if err != nil {
					t.Fatal(err)
				}
				broken := m.edit(append([]Frame(nil), first...), second, rng)
				a := NewAssembler(8 << 20)
				committed, rejected := false, false
				for _, frame := range broken {
					if unit, pushErr := a.Push(frame); pushErr == nil {
						if unit != nil {
							committed = true
						}
					} else {
						if pushErr.Error() != expectedError[m.name] {
							t.Fatalf("mutation %s error %q, want %s", m.name, pushErr, expectedError[m.name])
						}
						rejected = true
						break
					}
				}
				if committed || !rejected {
					t.Fatalf("mutation %s was accepted on iteration %d", m.name, n)
				}
				// Push the next complete record through the same assembler. Push resets
				// state on the rejection, which is the production recovery contract.
				var got *Unit
				for _, frame := range second {
					var pushErr error
					got, pushErr = a.Push(frame)
					if pushErr != nil {
						t.Fatalf("assembler did not recover after %s: %v", m.name, pushErr)
					}
				}
				if got == nil || got.Snapshot.Reference.JournalSeq != uint64(1000+n) {
					t.Fatalf("assembler state changed after %s", m.name)
				}
				committedSeq := got.Snapshot.Reference.JournalSeq
				if _, pushErr := a.Push(second[1]); pushErr == nil || pushErr.Error() != "JOURNAL_BEGIN_REQUIRED" {
					t.Fatalf("post-commit corruption error = %v", pushErr)
				}
				if got.Snapshot.Reference.JournalSeq != committedSeq {
					t.Fatalf("post-commit corruption changed committed result")
				}
			}
		})
	}
}

func TestGenerateJournalCompatibilityFixture(t *testing.T) {
	if os.Getenv("XONE_GENERATE_JOURNAL_FIXTURES") != "1" {
		t.Skip("set XONE_GENERATE_JOURNAL_FIXTURES=1 to regenerate deterministic vectors")
	}
	kinds := []string{"ONLINE_BASELINE_COMMIT", "BLOCK_COMMIT", "REORG_BEGIN", "REORG_COMMIT", "ONLINE_SCOPE_REVOKED"}
	vectors := make([]journalCompatVector, 0, 20)
	rng := rand.New(rand.NewSource(0x6a6f7572))
	for i := 0; i < 20; i++ {
		kind := kinds[i%len(kinds)]
		var u Unit
		for {
			u = journalRandomUnit(t, rng, uint64(9001+i), kind)
			if len(u.Snapshot.Pools) <= 2 {
				break
			}
		}
		if u.NormalizedFacts != nil {
			for bi := range u.NormalizedFacts.Blocks {
				for fi := range u.NormalizedFacts.Blocks[bi].Liquidity {
					if u.NormalizedFacts.Blocks[bi].Liquidity[fi].Concentrated != nil {
						u.NormalizedFacts.Blocks[bi].Liquidity[fi].Concentrated.Liquidity = "340282366920938463463374607431768211455"
						bi = len(u.NormalizedFacts.Blocks)
						break
					}
				}
			}
		}
		frames, err := Encode(u, 65536)
		if err != nil {
			t.Fatal(err)
		}
		vector := journalCompatVector{Kind: kind, WireBase64: make([]string, 0, len(frames)), Expected: u}
		for _, frame := range frames {
			wire, err := EncodeFrame(frame)
			if err != nil {
				t.Fatal(err)
			}
			vector.WireBase64 = append(vector.WireBase64, base64.StdEncoding.EncodeToString(wire))
		}
		vectors = append(vectors, vector)
	}
	b, err := json.Marshal(vectors)
	if err != nil {
		t.Fatal(err)
	}
	path := "tests/journal-go-generated.json"
	if err := os.WriteFile(path, append(b, '\n'), 0o644); err != nil {
		t.Fatal(err)
	}
}

func TestRustGeneratedCompatibilityFixture(t *testing.T) {
	path := "tests/journal-rust-generated.json"
	b, err := os.ReadFile(path)
	if os.IsNotExist(err) {
		t.Fatal("missing Rust-generated fixture")
	}
	if err != nil {
		t.Fatal(err)
	}
	var vectors []journalCompatVector
	if err := json.Unmarshal(b, &vectors); err != nil {
		t.Fatal(err)
	}
	if len(vectors) < 20 {
		t.Fatalf("Rust fixture has %d kinds", len(vectors))
	}
	assertJournalFixtureCoverage(t, vectors, "Rust-generated")
	for _, vector := range vectors {
		got := decodeWireFrames(t, vector)
		if got.Kind != vector.Kind {
			t.Fatalf("unexpected Rust-generated unit for %s: %#v", vector.Kind, got)
		}
	}
}

func TestGoGeneratedCompatibilityFixture(t *testing.T) {
	b, err := os.ReadFile("tests/journal-go-generated.json")
	if os.IsNotExist(err) {
		t.Fatal("missing Go-generated fixture")
	}
	if err != nil {
		t.Fatal(err)
	}
	var vectors []journalCompatVector
	if err := json.Unmarshal(b, &vectors); err != nil {
		t.Fatal(err)
	}
	if len(vectors) < 20 {
		t.Fatalf("Go fixture has %d records", len(vectors))
	}
	assertJournalFixtureCoverage(t, vectors, "Go-generated")
	for _, vector := range vectors {
		decodeWireFrames(t, vector)
	}
}

func TestJournalWireCorruptionRejected(t *testing.T) {
	b, err := os.ReadFile("tests/journal-go-generated.json")
	if err != nil {
		t.Fatal(err)
	}
	var vectors []journalCompatVector
	if err := json.Unmarshal(b, &vectors); err != nil {
		t.Fatal(err)
	}
	rng := rand.New(rand.NewSource(0x77c0de))
	for _, mode := range []string{"truncate", "flip", "tail"} {
		rejectedCount, harmlessCount := 0, 0
		for count := 0; count < 30; count++ {
			v := vectors[rng.Intn(len(vectors))]
			wires := make([][]byte, len(v.WireBase64))
			for i, encoded := range v.WireBase64 {
				wires[i], err = base64.StdEncoding.DecodeString(encoded)
				if err != nil {
					t.Fatal(err)
				}
			}
			index := rng.Intn(len(wires))
			wire := wires[index]
			original := append([]byte(nil), wire...)
			switch mode {
			case "truncate":
				remove := 1 + rng.Intn(len(wire)-1)
				wire = wire[:len(wire)-remove]
			case "flip":
				wire[rng.Intn(len(wire))] ^= byte(1 << rng.Intn(8))
			case "tail":
				for n := 1 + rng.Intn(8); n > 0; n-- {
					wire = append(wire, byte(rng.Intn(256)))
				}
			}
			_, decodeErr := DecodeFrame(wire)
			if decodeErr == nil && bytes.Equal(wire, original) {
				t.Fatal("wire mutation was a no-op")
			}
			if decodeErr == nil {
				frames := make([]Frame, len(wires))
				for i, raw := range wires {
					if i == index {
						raw = wire
					}
					frames[i], decodeErr = DecodeFrame(raw)
					if decodeErr != nil {
						break
					}
				}
				if decodeErr == nil {
					a := NewAssembler(8 << 20)
					for _, frame := range frames {
						_, decodeErr = a.Push(frame)
						if decodeErr != nil {
							break
						}
					}
					if decodeErr == nil {
						harmlessCount++
						continue
					}
				}
			}
			if decodeErr == nil {
				t.Fatal("wire mutation produced no rejection category")
			}
			allowed := map[string]map[string]bool{
				"truncate": {"JOURNAL_PROTOBUF_FRAME": true, "JOURNAL_FRAME_INVALID": true, "JOURNAL_FRAME_IDENTITY": true, "JOURNAL_CHUNK_SEQUENCE": true, "JOURNAL_CHUNK_SIZE": true, "JOURNAL_INCOMPLETE_COMMIT": true, "JOURNAL_PAYLOAD_CHECKSUM": true},
				"tail":     {"JOURNAL_PROTOBUF_FRAME": true, "JOURNAL_FRAME_INVALID": true, "JOURNAL_FRAME_IDENTITY": true, "JOURNAL_CHUNK_SEQUENCE": true, "JOURNAL_CHUNK_SIZE": true, "JOURNAL_INCOMPLETE_COMMIT": true, "JOURNAL_PAYLOAD_CHECKSUM": true},
				"flip": {
					"JOURNAL_PROTOBUF_FRAME": true, "JOURNAL_FRAME_INVALID": true,
					"JOURNAL_FRAME_IDENTITY": true, "JOURNAL_CHUNK_SEQUENCE": true,
					"JOURNAL_CHUNK_SIZE": true, "JOURNAL_PAYLOAD_CHECKSUM": true,
					"JOURNAL_PAYLOAD_IDENTITY": true, "JOURNAL_FRAME_KIND": true,
					"WIRE_REFERENCE_REQUIRED": true, "INVALID_CHAIN_KEY": true,
					"WIRE_DIGEST_WIDTH":      true,
					"JOURNAL_BEGIN_REQUIRED": true,
				},
			}[mode]
			if !allowed[decodeErr.Error()] {
				t.Fatalf("wire %s rejection category %q is not in the cross-language contract", mode, decodeErr)
			}
			rejectedCount++
		}
		if rejectedCount+harmlessCount != 30 {
			t.Fatalf("%s outcomes mismatch", mode)
		}
	}
}

func TestOversizedDeclarationRejectsBeforeReservation(t *testing.T) {
	frames, err := Encode(journalCase(t, 7701, "BLOCK_COMMIT", 0), 1024)
	if err != nil {
		t.Fatal(err)
	}
	for _, declared := range []uint64{0, 8<<20 - 1, 8 << 20, 8<<20 + 1} {
		a := NewAssembler(8 << 20)
		frames[0].PayloadBytes = declared
		_, err := a.Push(frames[0])
		switch {
		case declared == 0:
			if err == nil || err.Error() != "JOURNAL_FRAME_INVALID" || a.begin != nil || cap(a.data) != 0 {
				t.Fatalf("zero declaration was accepted or reserved memory: err=%v begin=%v cap=%d", err, a.begin != nil, cap(a.data))
			}
		case declared <= 8<<20:
			if err != nil || a.begin == nil || cap(a.data) > 1<<20 {
				t.Fatalf("boundary declaration %d was not accepted safely: err=%v begin=%v cap=%d", declared, err, a.begin != nil, cap(a.data))
			}
		default:
			if err == nil || err.Error() != "JOURNAL_FRAME_INVALID" {
				t.Fatalf("declared %d error %v", declared, err)
			}
			if a.begin != nil || cap(a.data) != 0 {
				t.Fatalf("declared %d reserved memory", declared)
			}
		}
	}
}

func TestJournalUint256MaximumRoundTrip(t *testing.T) {
	b, err := os.ReadFile("../../test/contracts/normalized-facts.json")
	if err != nil {
		t.Fatal(err)
	}
	var frames []Frame
	if err := json.Unmarshal(b, &frames); err != nil {
		t.Fatal(err)
	}
	unit := pushAll(t, frames)
	if unit == nil || unit.NormalizedFacts == nil || len(unit.NormalizedFacts.Blocks) == 0 || len(unit.NormalizedFacts.Blocks[0].Swaps) == 0 {
		t.Fatal("normalized-facts fixture did not commit")
	}
	const maxUint256 = "115792089237316195423570985008687907853269984665640564039457584007913129639935"
	if unit.NormalizedFacts.Blocks[0].Swaps[0].Amount0In != maxUint256 {
		t.Fatalf("uint256 maximum changed: %s", unit.NormalizedFacts.Blocks[0].Swaps[0].Amount0In)
	}
	raw, err := EncodeUnit(*unit)
	if err != nil {
		t.Fatal(err)
	}
	if roundTrip, err := DecodeUnit(raw); err != nil || roundTrip.NormalizedFacts.Blocks[0].Swaps[0].Amount0In != maxUint256 {
		t.Fatalf("uint256 maximum did not survive re-encoding: %v", err)
	}
}

func TestV3BurnTickLowerSurvivesEncoding(t *testing.T) {
	rng := rand.New(rand.NewSource(0x76636231))
	u := journalRandomUnit(t, rng, 20000, "BLOCK_COMMIT")
	var want int32
	for _, block := range u.NormalizedFacts.Blocks {
		for _, fact := range block.Liquidity {
			if fact.Kind == "BURN" && fact.Concentrated != nil {
				want = fact.Concentrated.TickLower
			}
		}
	}
	if want == 0 {
		t.Fatal("random generator did not produce a V3 BURN")
	}
	raw, err := EncodeUnit(u)
	if err != nil {
		t.Fatal(err)
	}
	back, err := DecodeUnit(raw)
	if err != nil {
		t.Fatal(err)
	}
	for _, block := range back.NormalizedFacts.Blocks {
		for _, fact := range block.Liquidity {
			if fact.Kind == "BURN" && fact.Concentrated != nil && fact.Concentrated.TickLower == want {
				return
			}
		}
	}
	t.Fatalf("V3 BURN tick_lower was not preserved, want %d", want)
}
