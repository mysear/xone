package reducer

import (
	"encoding/json"
	"errors"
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

// rruV3Model is an independent integer-only concentrated-liquidity model. It
// intentionally does not call reducer transitions or domain price helpers.
type rruV3Tick struct{ gross, net *big.Int }

type rruV3Model struct {
	price, liquidity *big.Int
	tick             int32
	spacing          int32
	fee              uint64
	ticks            map[int32]*rruV3Tick
	bitmap           map[int32]*big.Int
}

var rruFactors = [...]string{
	"fffcb933bd6fad37aa2d162d1a594001", "fff97272373d413259a46990580e213a",
	"fff2e50f5f656932ef12357cf3c7fdcc", "ffe5caca7e10e4e61c3624eaa0941cd0",
	"ffcb9843d60f6159c9db58835c926644", "ff973b41fa98c081472e6896dfb254c0",
	"ff2ea16466c96a3843ec78b326b52861", "fe5dee046a99a2a811c461f1969c3053",
	"fcbe86c7900a88aedcffc83b479aa3a4", "f987a7253ac413176f2b074cf7815e54",
	"f3392b0822b70005940c7a398e4b70f3", "e7159475a2c29b7443b29c7fa6e889d9",
	"d097f3bdfd2022b8845ad8f792aa5825", "a9f746462d870fdf8a65dc1f90e061e5",
	"70d869a156d2a1b890bb3df62baf32f7", "31be135f97d08fd981231505542fcfa6",
	"9aa508b5b7a84e1c677de54f3e99bc9", "5d6af8dedb81196699c329225ee604",
	"2216e584f5fa1ea926041bedfe98", "48a170391f7dc42444e8fa2",
}

func rruPriceAtTick(tick int32) *big.Int {
	abs := tick
	if abs < 0 {
		abs = -abs
	}
	ratio := new(big.Int).Lsh(big.NewInt(1), 128)
	for i, raw := range rruFactors {
		if uint32(abs)&(1<<i) == 0 {
			continue
		}
		factor, _ := new(big.Int).SetString(raw, 16)
		ratio.Rsh(new(big.Int).Mul(ratio, factor), 128)
	}
	if tick > 0 {
		ratio.Quo(new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 256), big.NewInt(1)), ratio)
	}
	mask := new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 32), big.NewInt(1))
	rem := new(big.Int).And(new(big.Int).Set(ratio), mask)
	ratio.Rsh(ratio, 32)
	if rem.Sign() != 0 {
		ratio.Add(ratio, big.NewInt(1))
	}
	return ratio
}

func rruTickAtPrice(price *big.Int) int32 {
	lo, hi := int32(-887272), int32(887271)
	for lo < hi {
		mid := lo + (hi-lo+1)/2
		if rruPriceAtTick(mid).Cmp(price) <= 0 {
			lo = mid
		} else {
			hi = mid - 1
		}
	}
	if lo >= 887272 {
		return 887271
	}
	return lo
}

func rruCeil(n, d *big.Int) *big.Int {
	q, rem := new(big.Int).QuoRem(new(big.Int).Set(n), d, new(big.Int))
	if rem.Sign() != 0 {
		q.Add(q, big.NewInt(1))
	}
	return q
}

func rruCopyInt(v *big.Int) *big.Int {
	if v == nil {
		return new(big.Int)
	}
	return new(big.Int).Set(v)
}

func newRRUV3Model() *rruV3Model {
	base := big.NewInt(1_000_000_000_000)
	m := &rruV3Model{price: new(big.Int).Lsh(big.NewInt(1), 96), liquidity: new(big.Int).Set(base), tick: 0, spacing: 60, fee: 3000, ticks: make(map[int32]*rruV3Tick), bitmap: make(map[int32]*big.Int)}
	m.ticks[-4800] = &rruV3Tick{gross: new(big.Int).Set(base), net: new(big.Int).Set(base)}
	m.ticks[4800] = &rruV3Tick{gross: new(big.Int).Set(base), net: new(big.Int).Neg(base)}
	m.refreshBitmap(-4800)
	m.refreshBitmap(4800)
	m.addPositionRaw(-2400, 2400, big.NewInt(100_000_000_000))
	// These positions give the generator both in-range and out-of-range
	// liquidity operations while the full-width base position keeps active L > 0.
	m.addPositionRaw(-300, 300, big.NewInt(100_000_000))
	m.addPositionRaw(-120, 120, big.NewInt(80_000_000))
	m.addPositionRaw(-60, 60, big.NewInt(80_000_000))
	m.addPositionRaw(600, 1200, big.NewInt(60_000_000))
	m.addPositionRaw(-1200, -600, big.NewInt(60_000_000))
	return m
}

func (m *rruV3Model) clone() *rruV3Model {
	c := &rruV3Model{price: rruCopyInt(m.price), liquidity: rruCopyInt(m.liquidity), tick: m.tick, spacing: m.spacing, fee: m.fee, ticks: make(map[int32]*rruV3Tick, len(m.ticks)), bitmap: make(map[int32]*big.Int, len(m.bitmap))}
	for k, v := range m.ticks {
		c.ticks[k] = &rruV3Tick{gross: rruCopyInt(v.gross), net: rruCopyInt(v.net)}
	}
	for k, v := range m.bitmap {
		c.bitmap[k] = rruCopyInt(v)
	}
	return c
}

func rruCompressed(tick, spacing int32) int32 {
	compressed := tick / spacing
	if tick%spacing < 0 {
		compressed--
	}
	return compressed
}

func (m *rruV3Model) refreshBitmap(tick int32) {
	compressed := rruCompressed(tick, m.spacing)
	word := compressed >> 8
	bitmap := m.bitmap[word]
	if bitmap == nil {
		bitmap = new(big.Int)
		m.bitmap[word] = bitmap
	}
	initialized := uint(0)
	if row := m.ticks[tick]; row != nil && row.gross.Sign() > 0 {
		initialized = 1
	}
	bitmap.SetBit(bitmap, int(compressed&255), initialized)
}

func (m *rruV3Model) addPositionRaw(lower, upper int32, amount *big.Int) {
	lo := m.ticks[lower]
	if lo == nil {
		lo = &rruV3Tick{gross: new(big.Int), net: new(big.Int)}
		m.ticks[lower] = lo
	}
	lo.gross.Add(lo.gross, amount)
	lo.net.Add(lo.net, amount)
	m.refreshBitmap(lower)
	hi := m.ticks[upper]
	if hi == nil {
		hi = &rruV3Tick{gross: new(big.Int), net: new(big.Int)}
		m.ticks[upper] = hi
	}
	hi.gross.Add(hi.gross, amount)
	hi.net.Sub(hi.net, amount)
	m.refreshBitmap(upper)
	if lower <= m.tick && m.tick < upper {
		m.liquidity.Add(m.liquidity, amount)
	}
}

func (m *rruV3Model) nextBoundary(zeroForOne bool) (int32, bool) {
	compressed := rruCompressed(m.tick, m.spacing)
	keys := make([]int32, 0, len(m.ticks))
	for tick, row := range m.ticks {
		if row.gross.Sign() > 0 {
			keys = append(keys, tick)
		}
	}
	sort.Slice(keys, func(i, j int) bool { return keys[i] < keys[j] })
	if zeroForOne {
		word := compressed &^ 255
		best := int32(-887272)
		found := false
		for _, tick := range keys {
			c := rruCompressed(tick, m.spacing)
			if c >= word && c <= compressed && tick <= m.tick {
				if !found || tick > best {
					best, found = tick, true
				}
			}
		}
		if found {
			if best <= -4800 {
				return 0, false
			}
			return best, true
		}
		boundary := word * m.spacing
		if boundary <= -4800 {
			return 0, false
		}
		return boundary, true // empty-word boundary, with zero net liquidity delta
	} else {
		start := compressed + 1
		word := start &^ 255
		for _, tick := range keys {
			c := rruCompressed(tick, m.spacing)
			if c >= start && c <= word+255 && tick > m.tick {
				if tick == 4800 {
					return 0, false
				}
				return tick, true
			}
		}
		boundary := (word + 255) * m.spacing
		if boundary >= 4800 {
			return 0, false
		}
		if boundary <= m.tick {
			boundary = (word + 256) * m.spacing
			if boundary >= 4800 || boundary <= m.tick {
				return 0, false
			}
		}
		return boundary, true
	}
}

func (m *rruV3Model) stepAmounts(start, end *big.Int, liquidity *big.Int, zeroForOne bool) (gross, output *big.Int) {
	distance := new(big.Int).Abs(new(big.Int).Sub(start, end))
	net := new(big.Int)
	if zeroForOne {
		net = rruCeil(new(big.Int).Lsh(new(big.Int).Mul(distance, liquidity), 96), new(big.Int).Mul(start, end))
		output = new(big.Int).Quo(new(big.Int).Mul(distance, liquidity), new(big.Int).Lsh(big.NewInt(1), 96))
	} else {
		net = rruCeil(new(big.Int).Mul(distance, liquidity), new(big.Int).Lsh(big.NewInt(1), 96))
		output = new(big.Int).Quo(new(big.Int).Lsh(new(big.Int).Mul(distance, liquidity), 96), new(big.Int).Mul(start, end))
	}
	gross = rruCeil(new(big.Int).Mul(net, big.NewInt(1_000_000)), big.NewInt(int64(1_000_000-m.fee)))
	return gross, output
}

func (m *rruV3Model) partialPrice(zeroForOne bool, net *big.Int) *big.Int {
	if zeroForOne {
		reserve := new(big.Int).Lsh(new(big.Int).Set(m.liquidity), 96)
		denom := new(big.Int).Add(reserve, new(big.Int).Mul(net, m.price))
		return rruCeil(new(big.Int).Mul(reserve, m.price), denom)
	}
	return new(big.Int).Add(m.price, new(big.Int).Quo(new(big.Int).Lsh(new(big.Int).Set(net), 96), m.liquidity))
}

func (m *rruV3Model) boundaryBudget(zeroForOne bool, count int) *big.Int {
	c := m.clone()
	budget := new(big.Int)
	for crossed := 0; crossed < count; {
		boundary, ok := c.nextBoundary(zeroForOne)
		if !ok {
			break
		}
		target := rruPriceAtTick(boundary)
		gross, _ := c.stepAmounts(c.price, target, c.liquidity, zeroForOne)
		budget.Add(budget, gross)
		row := c.ticks[boundary]
		if row == nil {
			row = &rruV3Tick{net: new(big.Int)}
		}
		if zeroForOne {
			c.liquidity.Sub(c.liquidity, row.net)
			c.tick = boundary - 1
		} else {
			c.liquidity.Add(c.liquidity, row.net)
			c.tick = boundary
		}
		c.price = target
		if gross.Sign() != 0 {
			crossed++
		}
	}
	return budget
}

type rruSwapResult struct {
	fact         domain.SwapFact
	crossings    int
	crossedTicks []int32
}

func (m *rruV3Model) swap(zeroForOne bool, amountIn *big.Int, block domain.BlockRef, tx, log uint64) (rruSwapResult, error) {
	remaining := new(big.Int).Set(amountIn)
	in0, in1, out0, out1 := new(big.Int), new(big.Int), new(big.Int), new(big.Int)
	startPrice := new(big.Int).Set(m.price)
	crossings := 0
	crossedTicks := make([]int32, 0)
	for remaining.Sign() > 0 {
		boundary, ok := m.nextBoundary(zeroForOne)
		if !ok {
			break
		}
		target := rruPriceAtTick(boundary)
		grossNeed, outNeed := m.stepAmounts(m.price, target, m.liquidity, zeroForOne)
		if remaining.Cmp(grossNeed) < 0 {
			net := new(big.Int).Mul(remaining, big.NewInt(int64(1_000_000-m.fee)))
			net.Quo(net, big.NewInt(1_000_000))
			end := m.partialPrice(zeroForOne, net)
			if end.Cmp(m.price) == 0 {
				break
			}
			_, stepOutput := m.stepAmounts(m.price, end, m.liquidity, zeroForOne)
			if zeroForOne {
				out1.Add(out1, stepOutput)
			} else {
				out0.Add(out0, stepOutput)
			}
			if zeroForOne {
				in0.Add(in0, remaining)
			} else {
				in1.Add(in1, remaining)
			}
			m.price = end
			m.tick = rruTickAtPrice(end)
			remaining.SetInt64(0)
			break
		}
		if zeroForOne {
			in0.Add(in0, grossNeed)
			out1.Add(out1, outNeed)
		} else {
			in1.Add(in1, grossNeed)
			out0.Add(out0, outNeed)
		}
		remaining.Sub(remaining, grossNeed)
		row := m.ticks[boundary]
		if row == nil {
			row = &rruV3Tick{net: new(big.Int)}
		}
		if zeroForOne {
			m.liquidity.Sub(m.liquidity, row.net)
			m.tick = boundary - 1
		} else {
			m.liquidity.Add(m.liquidity, row.net)
			m.tick = boundary
		}
		if m.liquidity.Sign() <= 0 {
			return rruSwapResult{}, fmt.Errorf("model active liquidity became non-positive at %d", boundary)
		}
		m.price = target
		crossings++
		crossedTicks = append(crossedTicks, boundary)
	}
	if in0.Sign() == 0 && in1.Sign() == 0 {
		_, down := m.nextBoundary(true)
		_, up := m.nextBoundary(false)
		return rruSwapResult{}, fmt.Errorf("model zero swap from %s tick=%d dir=%v amount=%s down=%v up=%v ticks=%d", startPrice, m.tick, zeroForOne, amountIn, down, up, len(m.ticks))
	}
	fact := domain.SwapFact{EventID: domain.SwapEventID(block, tx, log), TxHash: fmt.Sprintf("0x%064x", tx+log+1), TxIndex: tx, LogIndex: log, PoolID: rruV3PoolID, Token0: rruToken0, Token1: rruToken1,
		Amount0In: domain.Amount(in0.String()), Amount1In: domain.Amount(in1.String()), Amount0Out: domain.Amount(out0.String()), Amount1Out: domain.Amount(out1.String()),
		Concentrated: &domain.ConcentratedSwapState{SqrtPriceX96: domain.Amount(m.price.String()), Tick: m.tick, Liquidity: domain.Amount(m.liquidity.String())}}
	return rruSwapResult{fact: fact, crossings: crossings, crossedTicks: crossedTicks}, nil
}

func (m *rruV3Model) positionAmounts(lower, upper int32, amount *big.Int, mint bool) (*big.Int, *big.Int) {
	lo, hi := rruPriceAtTick(lower), rruPriceAtTick(upper)
	calc := func(a, b *big.Int, side int) *big.Int {
		distance := new(big.Int).Abs(new(big.Int).Sub(a, b))
		var n, d *big.Int
		if side == 0 {
			n, d = new(big.Int).Lsh(new(big.Int).Mul(distance, amount), 96), new(big.Int).Mul(a, b)
		} else {
			n, d = new(big.Int).Mul(distance, amount), new(big.Int).Lsh(big.NewInt(1), 96)
		}
		if mint {
			return rruCeil(n, d)
		}
		return new(big.Int).Quo(n, d)
	}
	zero, one := new(big.Int), new(big.Int)
	switch {
	case m.tick < lower:
		zero = calc(lo, hi, 0)
	case m.tick < upper:
		zero, one = calc(m.price, hi, 0), calc(lo, m.price, 1)
	default:
		one = calc(lo, hi, 1)
	}
	return zero, one
}

func (m *rruV3Model) changePosition(lower, upper int32, amount *big.Int, mint bool, block domain.BlockRef, tx, log uint64) (domain.LiquidityFact, error) {
	rowLo, rowHi := m.ticks[lower], m.ticks[upper]
	if !mint {
		if rowLo == nil || rowHi == nil || rowLo.gross.Cmp(amount) < 0 || rowHi.gross.Cmp(amount) < 0 {
			return domain.LiquidityFact{}, fmt.Errorf("burn without position")
		}
	}
	amount0, amount1 := m.positionAmounts(lower, upper, amount, mint)
	signed := new(big.Int).Set(amount)
	if !mint {
		signed.Neg(signed)
	}
	if rowLo == nil {
		rowLo = &rruV3Tick{gross: new(big.Int), net: new(big.Int)}
		m.ticks[lower] = rowLo
	}
	if rowHi == nil {
		rowHi = &rruV3Tick{gross: new(big.Int), net: new(big.Int)}
		m.ticks[upper] = rowHi
	}
	rowLo.gross.Add(rowLo.gross, signed)
	rowLo.net.Add(rowLo.net, signed)
	m.refreshBitmap(lower)
	rowHi.gross.Add(rowHi.gross, signed)
	rowHi.net.Sub(rowHi.net, signed)
	m.refreshBitmap(upper)
	if lower <= m.tick && m.tick < upper {
		m.liquidity.Add(m.liquidity, signed)
	}
	if m.liquidity.Sign() <= 0 {
		return domain.LiquidityFact{}, fmt.Errorf("position removed base liquidity")
	}
	owner := "0x" + strings.Repeat("4", 40)
	event := domain.LiquidityFact{EventID: domain.SwapEventID(block, tx, log), TxHash: fmt.Sprintf("0x%064x", tx+log+77), TxIndex: tx, LogIndex: log, PoolID: rruV3PoolID, Token0: rruToken0, Token1: rruToken1, Kind: "BURN", Amount0: domain.Amount(amount0.String()), Amount1: domain.Amount(amount1.String()), AmountUnit: domain.TokenAtomAmountUnit, Concentrated: &domain.ConcentratedLiquidityChange{Owner: owner, TickLower: lower, TickUpper: upper, Liquidity: domain.Amount(amount.String())}}
	if mint {
		event.Kind = "MINT"
		event.Sender = owner
	}
	return event, nil
}

func (m *rruV3Model) pool() domain.Pool {
	words := map[int32]*big.Int{}
	for word, bitmap := range m.bitmap {
		if bitmap.Sign() == 0 {
			continue
		}
		words[word] = rruCopyInt(bitmap)
	}
	wordKeys := make([]int32, 0, len(words))
	for word := range words {
		wordKeys = append(wordKeys, word)
	}
	sort.Slice(wordKeys, func(i, j int) bool { return wordKeys[i] < wordKeys[j] })
	tickKeys := make([]int32, 0, len(m.ticks))
	for tick, row := range m.ticks {
		if row.gross.Sign() > 0 {
			tickKeys = append(tickKeys, tick)
		}
	}
	sort.Slice(tickKeys, func(i, j int) bool { return tickKeys[i] < tickKeys[j] })
	state := &domain.V3State{SqrtPriceX96: domain.Amount(m.price.String()), Tick: m.tick, Liquidity: domain.Amount(m.liquidity.String()), TickSpacing: m.spacing, Factory: "0x" + strings.Repeat("3", 40), CodeSHA256: strings.Repeat("a", 64), MaxSteps: 512}
	for _, word := range wordKeys {
		state.TickWords = append(state.TickWords, domain.V3BitmapWord{WordPos: word, Bitmap: domain.Amount(words[word].String())})
	}
	for _, tick := range tickKeys {
		row := m.ticks[tick]
		state.Ticks = append(state.Ticks, domain.V3Tick{Tick: tick, LiquidityGross: domain.Amount(row.gross.String()), LiquidityNet: row.net.String()})
	}
	return domain.Pool{ChainKey: "evm:1", PoolID: rruV3PoolID, Protocol: "uniswap-v3", Token0: rruToken0, Token1: rruToken1, Reserve0: "0", Reserve1: "0", FeeNumerator: m.fee, FeeDenominator: 1_000_000, AdapterVersion: "uniswap-v3/core-1", TokenBehavior: "standard", V3: state}
}

const (
	rruV2PoolID = "0x1111111111111111111111111111111111111111"
	rruV3PoolID = "0x8888888888888888888888888888888888888888"
	rruToken0   = "0x2222222222222222222222222222222222222222"
	rruToken1   = "0x3333333333333333333333333333333333333333"
)

var rruSeedGate = make(chan struct{}, 4)

type rruV2Model struct {
	x, y, cum0, cum1 *big.Int
	stamp            uint32
}

func newRRUV2Model() *rruV2Model {
	return &rruV2Model{x: big.NewInt(1_000_000_000_000), y: big.NewInt(2_000_000_000_000), cum0: new(big.Int), cum1: new(big.Int), stamp: 100}
}

func (m *rruV2Model) clone() *rruV2Model {
	return &rruV2Model{x: rruCopyInt(m.x), y: rruCopyInt(m.y), cum0: rruCopyInt(m.cum0), cum1: rruCopyInt(m.cum1), stamp: m.stamp}
}

func (m *rruV2Model) advance(stamp uint32) {
	elapsed := uint64(stamp - m.stamp)
	if elapsed != 0 {
		p0 := new(big.Int).Quo(new(big.Int).Lsh(new(big.Int).Set(m.y), 112), m.x)
		p1 := new(big.Int).Quo(new(big.Int).Lsh(new(big.Int).Set(m.x), 112), m.y)
		m.cum0.Add(m.cum0, new(big.Int).Mul(p0, new(big.Int).SetUint64(elapsed)))
		m.cum1.Add(m.cum1, new(big.Int).Mul(p1, new(big.Int).SetUint64(elapsed)))
	}
	m.stamp = stamp
}

func (m *rruV2Model) pool(block domain.BlockRef) domain.Pool {
	return domain.Pool{ChainKey: "evm:1", PoolID: rruV2PoolID, Protocol: domain.V2CompleteProtocol, Token0: rruToken0, Token1: rruToken1, Reserve0: domain.Amount(m.x.String()), Reserve1: domain.Amount(m.y.String()), FeeNumerator: 3, FeeDenominator: 1000, AdapterVersion: domain.V2CompleteAdapterVersion, TokenBehavior: "standard", V2: &domain.V2State{Factory: "0x" + strings.Repeat("4", 40), CodeSHA256: domain.V2CompletePairCodeSHA256, Swap: &domain.V2SwapState{RawBalance0: domain.Amount(m.x.String()), RawBalance1: domain.Amount(m.y.String()), Unlocked: true, BlockTimestampLast: m.stamp, Price0CumulativeLast: domain.Amount(m.cum0.String()), Price1CumulativeLast: domain.Amount(m.cum1.String()), FactoryCodeSHA256: domain.V2CompleteFactoryCodeSHA256, BankBlockNumber: block.Number, BankBlockHash: block.Hash, BankUnixTimestamp: uint64(block.TimestampMS / 1000)}}}
}

type rruWorld struct {
	snapshot domain.Snapshot
	v2       *rruV2Model
	v3       *rruV3Model
}

func (w *rruWorld) clone() *rruWorld {
	return &rruWorld{snapshot: clone(w.snapshot), v2: w.v2.clone(), v3: w.v3.clone()}
}

func rruInitialWorld(t *testing.T) *rruWorld {
	t.Helper()
	v2, v3 := newRRUV2Model(), newRRUV3Model()
	block := domain.BlockRef{ChainKey: "evm:1", Number: 100, Hash: fmt.Sprintf("0x%064x", 100), ParentHash: fmt.Sprintf("0x%064x", 99), TimestampMS: 100000}
	base, err := domain.NewCurrentStateBaseline(block, []domain.Pool{v2.pool(block), v3.pool()}, "chain-parser-go", 1, 0)
	if err != nil {
		t.Fatal(err)
	}
	base.Reference.OnlineGeneration, base.Reference.WriterEpoch, base.Reference.JournalSeq = 1, 1, 1
	return &rruWorld{snapshot: base, v2: v2, v3: v3}
}

type rruBlockResult struct {
	world        *rruWorld
	facts        domain.FactBlock
	crossings    []int
	crossedTicks []int32
	directions   []bool
	multi        bool
	clearedTicks []int32
}

func rruBlock(parent *rruWorld, block domain.BlockRef, r *rand.Rand) (rruBlockResult, error) {
	w := parent.clone()
	w.snapshot.Reference.JournalSeq++
	w.snapshot.Reference.Block = block
	fb := domain.FactBlock{Block: block}
	logIndex := uint64(1)
	count := r.Intn(5)
	if count > 0 {
		count = 1 + r.Intn(4)
	}
	crossings := make([]int, 0, count)
	directions := make([]bool, 0, count)
	clearedTicks := make([]int32, 0)
	crossedTicks := make([]int32, 0)
	for tx := 0; tx < count; tx++ {
		txHash := fmt.Sprintf("0x%064x", uint64(block.Number)*100+uint64(tx)+1)
		choice := r.Intn(6)
		if choice <= 1 {
			zeroForOne := r.Intn(2) == 0
			if _, ok := w.v3.nextBoundary(zeroForOne); !ok {
				zeroForOne = !zeroForOne
			}
			mode := r.Intn(3)
			budget1 := w.v3.boundaryBudget(zeroForOne, 1)
			amount := new(big.Int).Set(budget1)
			if mode == 0 {
				if amount.Cmp(big.NewInt(2)) <= 0 {
					amount.Add(amount, big.NewInt(2))
				} else {
					amount.Quo(amount, big.NewInt(2))
				}
			} else if mode == 1 {
				// Exact boundary input avoids an unspendable one-unit fee dust
				// remainder in the receipt validator.
			} else {
				amount.Set(w.v3.boundaryBudget(zeroForOne, 3))
			}
			res, err := w.v3.swap(zeroForOne, amount, block, uint64(tx), logIndex)
			if err != nil {
				return rruBlockResult{}, err
			}
			res.fact.TxHash = txHash
			fb.Swaps = append(fb.Swaps, res.fact)
			crossings = append(crossings, res.crossings)
			crossedTicks = append(crossedTicks, res.crossedTicks...)
			directions = append(directions, zeroForOne)
			// The V3 receipt does not carry a V2 Sync event. V2 facts are emitted
			// independently and retain their own transaction and log sequence.
			logIndex++
		} else if choice == 2 {
			w.v2.advance(uint32(block.TimestampMS / 1000))
			zeroForOne := r.Intn(2) == 0
			input := big.NewInt(int64(100 + r.Intn(100_000)))
			feeIn := new(big.Int).Mul(input, big.NewInt(997))
			feeIn.Quo(feeIn, big.NewInt(1000))
			var out *big.Int
			var in0, in1, out0, out1 *big.Int
			if zeroForOne {
				out = new(big.Int).Quo(new(big.Int).Mul(w.v2.y, feeIn), new(big.Int).Add(w.v2.x, feeIn))
				in0, in1, out0, out1 = input, new(big.Int), new(big.Int), out
				w.v2.x.Add(w.v2.x, input)
				w.v2.y.Sub(w.v2.y, out)
			} else {
				out = new(big.Int).Quo(new(big.Int).Mul(w.v2.x, feeIn), new(big.Int).Add(w.v2.y, feeIn))
				in0, in1, out0, out1 = new(big.Int), input, out, new(big.Int)
				w.v2.y.Add(w.v2.y, input)
				w.v2.x.Sub(w.v2.x, out)
			}
			fb.Liquidity = append(fb.Liquidity, domain.LiquidityFact{EventID: domain.SwapEventID(block, uint64(tx), logIndex), TxHash: txHash, TxIndex: uint64(tx), LogIndex: logIndex, PoolID: rruV2PoolID, Token0: rruToken0, Token1: rruToken1, Kind: "SYNC", Amount0: domain.Amount(w.v2.x.String()), Amount1: domain.Amount(w.v2.y.String()), AmountUnit: domain.TokenAtomAmountUnit})
			fb.Swaps = append(fb.Swaps, domain.SwapFact{EventID: domain.SwapEventID(block, uint64(tx), logIndex+1), TxHash: txHash, TxIndex: uint64(tx), LogIndex: logIndex + 1, PoolID: rruV2PoolID, Token0: rruToken0, Token1: rruToken1, Amount0In: domain.Amount(in0.String()), Amount1In: domain.Amount(in1.String()), Amount0Out: domain.Amount(out0.String()), Amount1Out: domain.Amount(out1.String())})
			logIndex += 2
		} else {
			mint := choice == 3 || choice == 5 && r.Intn(2) == 0
			var lower, upper int32
			if mint && w.v3.tick >= -60 && w.v3.tick < 60 || r.Intn(2) == 0 {
				lower, upper = -60, 60
			} else if w.v3.tick < 0 {
				lower, upper = 600, 1200
			} else {
				lower, upper = -1200, -600
			}
			if !mint {
				eligible := [][2]int32{{-60, 60}, {600, 1200}, {-1200, -600}}
				valid := make([][2]int32, 0, len(eligible))
				for _, pair := range eligible {
					lo, hi := w.v3.ticks[pair[0]], w.v3.ticks[pair[1]]
					if lo != nil && hi != nil && lo.gross.Cmp(big.NewInt(1)) >= 0 && hi.gross.Cmp(big.NewInt(1)) >= 0 {
						valid = append(valid, pair)
					}
				}
				if len(valid) == 0 {
					mint = true
				} else {
					pair := valid[r.Intn(len(valid))]
					lower, upper = pair[0], pair[1]
				}
			}
			amount := big.NewInt(int64(1 + r.Intn(2_000_000)))
			if !mint {
				amount = big.NewInt(1)
				if row := w.v3.ticks[lower]; row != nil && row.gross.Cmp(amount) >= 0 {
					if r.Intn(3) == 0 {
						amount = new(big.Int).Set(row.gross)
					} else {
						amount = new(big.Int).Quo(new(big.Int).Set(row.gross), big.NewInt(2))
					}
					if amount.Sign() == 0 {
						amount.SetInt64(1)
					}
					if amount.Cmp(big.NewInt(1_000_000)) > 0 && amount.Cmp(row.gross) != 0 {
						amount.SetInt64(1_000_000)
					}
				}
			}
			event, err := w.v3.changePosition(lower, upper, amount, mint, block, uint64(tx), logIndex)
			if err != nil {
				return rruBlockResult{}, err
			}
			event.TxHash = txHash
			fb.Liquidity = append(fb.Liquidity, event)
			if !mint {
				if row := w.v3.ticks[lower]; row != nil && row.gross.Sign() == 0 {
					clearedTicks = append(clearedTicks, lower)
				}
				if row := w.v3.ticks[upper]; row != nil && row.gross.Sign() == 0 {
					clearedTicks = append(clearedTicks, upper)
				}
			}
			logIndex++
		}
	}
	// Keep facts in receipt order, since each slice is independently validated
	// by the decoder and the replay merges them by LogIndex.
	sort.Slice(fb.Swaps, func(i, j int) bool { return fb.Swaps[i].LogIndex < fb.Swaps[j].LogIndex })
	sort.Slice(fb.Liquidity, func(i, j int) bool { return fb.Liquidity[i].LogIndex < fb.Liquidity[j].LogIndex })
	w.snapshot.Pools = []domain.Pool{w.v2.pool(block), w.v3.pool()}
	return rruBlockResult{world: w, facts: fb, multi: count > 1, crossings: crossings, crossedTicks: crossedTicks, directions: directions, clearedTicks: clearedTicks}, nil
}

func rruDecoder() string {
	return domain.NativeUniswapV3SwapDecoder + domain.PairLiquidityDecoderSuffix + domain.CLLiquidityDecoderSuffix + domain.CLSwapStateDecoderSuffix
}

func rruSettlementDecoder() string {
	return domain.AvalancheSettlementDecoder + domain.PairLiquidityDecoderSuffix + domain.CLLiquidityDecoderSuffix + domain.CLSwapStateDecoderSuffix
}

func rruSetChain(snapshot *domain.Snapshot, chain string) {
	snapshot.Reference.Block.ChainKey = chain
	for i := range snapshot.Pools {
		snapshot.Pools[i].ChainKey = chain
	}
}

func rruRetagBlock(snapshot *domain.Snapshot, block domain.BlockRef) {
	snapshot.Reference.Block = block
	for i := range snapshot.Pools {
		if snapshot.Pools[i].V2 != nil && snapshot.Pools[i].V2.Swap != nil {
			snapshot.Pools[i].V2.Swap.BankBlockNumber = block.Number
			snapshot.Pools[i].V2.Swap.BankBlockHash = block.Hash
			snapshot.Pools[i].V2.Swap.BankUnixTimestamp = uint64(block.TimestampMS / 1000)
		}
	}
}

func rruBatch(blocks []domain.FactBlock, reverted []domain.BlockRef) *domain.FactBatch {
	return &domain.FactBatch{SchemaVersion: 1, DecoderVersion: rruDecoder(), Blocks: blocks, RevertedBlocks: reverted}
}

func rruPersistedCurrent(store *Store) (domain.Snapshot, error) {
	raw, closer, err := store.db.Get([]byte("online/current"))
	if err != nil {
		return domain.Snapshot{}, err
	}
	defer closer.Close()
	var snapshot domain.Snapshot
	if err := json.Unmarshal(raw, &snapshot); err != nil {
		return domain.Snapshot{}, err
	}
	return snapshot, nil
}

func rruAssertRecord(store *Store, after uint64, kind string, facts *domain.FactBatch, blocks []domain.BlockRef) error {
	raw, closer, err := store.db.Get([]byte(fmt.Sprintf("journal/%020d", after+1)))
	if err != nil {
		return err
	}
	defer closer.Close()
	var record domain.Record
	if err = json.Unmarshal(raw, &record); err != nil {
		return err
	}
	if record.Kind != kind || record.NormalizedFacts == nil {
		return errors.New("record kind/facts mismatch")
	}
	gotFacts := record.NormalizedFacts
	if gotFacts.SchemaVersion != facts.SchemaVersion || gotFacts.DecoderVersion != facts.DecoderVersion || len(gotFacts.RevertedBlocks) != len(facts.RevertedBlocks) {
		return errors.New("record batch metadata mismatch")
	}
	for i := range facts.RevertedBlocks {
		if gotFacts.RevertedBlocks[i] != facts.RevertedBlocks[i] {
			return fmt.Errorf("record reverted block %d mismatch", i)
		}
	}
	if len(gotFacts.Blocks) != len(blocks) {
		return fmt.Errorf("record block count=%d want=%d", len(gotFacts.Blocks), len(blocks))
	}
	for i, block := range blocks {
		if gotFacts.Blocks[i].Block != block {
			return fmt.Errorf("record block %d mismatch", i)
		}
		if len(gotFacts.Blocks[i].Swaps) != len(facts.Blocks[i].Swaps) || len(gotFacts.Blocks[i].Liquidity) != len(facts.Blocks[i].Liquidity) {
			return fmt.Errorf("record facts count mismatch block=%d swaps=%d/%d liquidity=%d/%d", i, len(gotFacts.Blocks[i].Swaps), len(facts.Blocks[i].Swaps), len(gotFacts.Blocks[i].Liquidity), len(facts.Blocks[i].Liquidity))
		}
		for j := range facts.Blocks[i].Swaps {
			if !reflect.DeepEqual(gotFacts.Blocks[i].Swaps[j], facts.Blocks[i].Swaps[j]) {
				return fmt.Errorf("record swap mismatch block=%d index=%d", i, j)
			}
		}
		for j := range facts.Blocks[i].Liquidity {
			if !reflect.DeepEqual(gotFacts.Blocks[i].Liquidity[j], facts.Blocks[i].Liquidity[j]) {
				return fmt.Errorf("record liquidity mismatch block=%d index=%d", i, j)
			}
		}
	}
	return nil
}

func rruCloneFacts(f domain.FactBlock) domain.FactBlock {
	c := f
	c.Swaps = append([]domain.SwapFact(nil), f.Swaps...)
	c.Liquidity = append([]domain.LiquidityFact(nil), f.Liquidity...)
	for i := range c.Swaps {
		if f.Swaps[i].Concentrated != nil {
			v := *f.Swaps[i].Concentrated
			c.Swaps[i].Concentrated = &v
		}
	}
	for i := range c.Liquidity {
		if f.Liquidity[i].Concentrated != nil {
			v := *f.Liquidity[i].Concentrated
			c.Liquidity[i].Concentrated = &v
		}
	}
	return c
}

func rruTamperReorgFacts(batch *domain.FactBatch) bool {
	for i := range batch.Blocks {
		block := &batch.Blocks[i]
		for j := range block.Swaps {
			swap := &block.Swaps[j]
			if swap.Concentrated != nil {
				swap.Concentrated.Liquidity = domain.Amount(new(big.Int).Add(swap.Concentrated.Liquidity.Big(), big.NewInt(1)).String())
				return true
			}
			swap.Amount0In = domain.Amount(new(big.Int).Add(swap.Amount0In.Big(), big.NewInt(1)).String())
			return true
		}
		for j := range block.Liquidity {
			block.Liquidity[j].Amount0 = domain.Amount(new(big.Int).Add(block.Liquidity[j].Amount0.Big(), big.NewInt(1)).String())
			return true
		}
	}
	if len(batch.Blocks) > 0 {
		batch.Blocks[0].Block.TimestampMS++
		return true
	}
	return false
}

func TestRandomReorgUnifiedFacts(t *testing.T) {
	t.Parallel()
	rruSeedGate <- struct{}{}
	defer func() { <-rruSeedGate }()
	counts := map[string]int{}
	var accepted, windows, multi, samePoolMulti, cross0, cross1, cross2, v3Down, v3Up, mintIn, mintOut, burnIn, burnOut, clearedBurns, crossedAfterClear int
	for seed := int64(0); seed < 24; seed++ {
		r := rand.New(rand.NewSource(seed + 0x5200))
		world := rruInitialWorld(t)
		initial := world.clone()
		history := []rruBlockResult{}
		events := []string{"baseline"}
		pendingClear := make(map[int32]bool)
		for step := 0; step < 80; step++ {
			block := domain.BlockRef{ChainKey: "evm:1", Number: world.snapshot.Reference.Block.Number + 1, Hash: fmt.Sprintf("0x%064x", uint64(seed)*1000+uint64(step)+500), ParentHash: world.snapshot.Reference.Block.Hash, TimestampMS: world.snapshot.Reference.Block.TimestampMS + 1000}
			res, err := rruBlock(world, block, r)
			if err != nil {
				t.Fatalf("seed=%d step=%d events=%s generator: %v", seed, step, strings.Join(events, ","), err)
			}
			child := res.world.snapshot
			facts := rruBatch([]domain.FactBlock{res.facts}, nil)
			if child.Reference.Block.ParentHash != world.snapshot.Reference.Block.Hash || child.Reference.JournalSeq != world.snapshot.Reference.JournalSeq+1 || child.Reference.CanonicalEpoch != world.snapshot.Reference.CanonicalEpoch || child.Reference.OnlineGeneration != world.snapshot.Reference.OnlineGeneration || child.Reference.WriterEpoch < world.snapshot.Reference.WriterEpoch {
				t.Fatalf("seed=%d step=%d events=%s invalid reference progression parent=%s child=%s", seed, step, strings.Join(events, ","), world.snapshot.Reference.Block.Hash, child.Reference.Block.Hash)
			}
			if err := facts.Validate("BLOCK_COMMIT", child.Reference.Block); err != nil {
				t.Fatalf("seed=%d step=%d events=%s facts invalid: %v", seed, step, strings.Join(events, ","), err)
			}
			if err := ValidateRecoveryTransition(world.snapshot, child.Reference.Block, child.Pools, []domain.FactBlock{res.facts}, facts.DecoderVersion); err != nil {
				t.Fatalf("seed=%d step=%d events=%s valid transition rejected: %v facts=%#v", seed, step, strings.Join(events, ","), err, res.facts)
			}
			accepted++
			for _, tick := range res.clearedTicks {
				clearedBurns++
				pendingClear[tick] = true
			}
			for _, tick := range res.crossedTicks {
				if pendingClear[tick] {
					crossedAfterClear++
					delete(pendingClear, tick)
				}
			}
			if res.multi {
				multi++
			}
			for _, zeroForOne := range res.directions {
				if zeroForOne {
					v3Down++
				} else {
					v3Up++
				}
			}
			poolEvents := make(map[string]int)
			for _, swap := range res.facts.Swaps {
				poolEvents[swap.PoolID]++
			}
			for _, event := range res.facts.Liquidity {
				poolEvents[event.PoolID]++
			}
			for _, count := range poolEvents {
				if count >= 2 {
					samePoolMulti++
					break
				}
			}
			for _, crossing := range res.crossings {
				switch {
				case crossing == 0:
					cross0++
				case crossing == 1:
					cross1++
				default:
					cross2++
				}
			}
			for _, event := range res.facts.Liquidity {
				if event.Concentrated == nil {
					continue
				}
				inside := event.Concentrated.TickLower <= world.v3.tick && world.v3.tick < event.Concentrated.TickUpper
				if event.Kind == "MINT" && inside {
					mintIn++
				} else if event.Kind == "MINT" {
					mintOut++
				} else if inside {
					burnIn++
				} else {
					burnOut++
				}
			}
			// Every legal sample gets one independent single-point mutation.
			badFacts := rruCloneFacts(res.facts)
			badChild := clone(child)
			applicable := []int{10, 11}
			if len(badFacts.Swaps) > 0 && badFacts.Swaps[0].Concentrated != nil {
				applicable = append(applicable, 0, 1, 2)
			}
			if len(badChild.Pools[1].V3.Ticks) > 0 {
				applicable = append(applicable, 3)
			}
			if len(badChild.Pools[1].V3.TickWords) > 1 {
				applicable = append(applicable, 4)
			}
			if len(badFacts.Swaps) > 0 || len(badFacts.Liquidity) > 0 {
				applicable = append(applicable, 5, 7, 8)
			}
			if len(badFacts.Swaps) > 0 {
				applicable = append(applicable, 6)
			}
			for _, event := range badFacts.Liquidity {
				if event.Kind == "SYNC" {
					applicable = append(applicable, 9)
					applicable = append(applicable, 12)
					break
				}
			}
			kind := applicable[r.Intn(len(applicable))]
			badRejected := false
			switch kind {
			case 0:
				if len(badFacts.Swaps) > 0 && badFacts.Swaps[0].Concentrated != nil {
					badFacts.Swaps[0].Concentrated.SqrtPriceX96 = "1"
				}
				counts["price"]++
			case 1:
				if len(badFacts.Swaps) > 0 && badFacts.Swaps[0].Concentrated != nil {
					badFacts.Swaps[0].Concentrated.Tick = domain.MaxV3Tick
				}
				counts["tick"]++
			case 2:
				if len(badFacts.Swaps) > 0 && badFacts.Swaps[0].Concentrated != nil {
					badFacts.Swaps[0].Concentrated.Liquidity = domain.Amount(new(big.Int).Add(badFacts.Swaps[0].Concentrated.Liquidity.Big(), big.NewInt(1)).String())
				}
				counts["liquidity"]++
			case 3:
				if len(badChild.Pools[1].V3.Ticks) > 0 {
					badChild.Pools[1].V3.Ticks[0].LiquidityNet = new(big.Int).Add(badChild.Pools[1].V3.Ticks[0].LiquidityGross.Big(), big.NewInt(1)).String()
				}
				counts["tick_net"]++
			case 4:
				if len(badChild.Pools[1].V3.TickWords) > 1 {
					badChild.Pools[1].V3.TickWords[1].Bitmap = "0"
				}
				counts["bitmap"]++
			case 5:
				if len(badFacts.Swaps) > 0 {
					badFacts.Swaps[0].Amount0In = domain.Amount(new(big.Int).Add(badFacts.Swaps[0].Amount0In.Big(), big.NewInt(1_000_000_000)).String())
				} else if len(badFacts.Liquidity) > 0 {
					badFacts.Liquidity[0].Amount0 = domain.Amount(new(big.Int).Add(badFacts.Liquidity[0].Amount0.Big(), big.NewInt(1)).String())
				}
				counts["amount"]++
			case 6:
				if len(badFacts.Swaps) > 0 {
					if badFacts.Swaps[0].Amount0In != "0" {
						badFacts.Swaps[0].Amount1In = "1"
					} else {
						badFacts.Swaps[0].Amount0In = "1"
					}
				}
				counts["fee_side"]++
			case 7:
				if len(badFacts.Swaps) > 0 {
					badFacts.Swaps[0].LogIndex++
				} else if len(badFacts.Liquidity) > 0 {
					badFacts.Liquidity[0].LogIndex++
				}
				counts["log_order"]++
			case 8:
				if len(badFacts.Swaps) > 0 {
					badFacts.Swaps = append(badFacts.Swaps, badFacts.Swaps[0])
				} else if len(badFacts.Liquidity) > 0 {
					badFacts.Liquidity = append(badFacts.Liquidity, badFacts.Liquidity[0])
				}
				counts["duplicate"]++
			case 9:
				// The V2 contract requires a Sync companion. A block without that
				// witness has no omission proof, so use its missing block identity.
				removed := false
				for i := range badFacts.Liquidity {
					if badFacts.Liquidity[i].Kind == "SYNC" {
						badFacts.Liquidity = append(badFacts.Liquidity[:i], badFacts.Liquidity[i+1:]...)
						removed = true
						break
					}
				}
				if !removed {
					badFacts.Block = domain.BlockRef{}
				}
				counts["missing"]++
			case 10:
				badFacts.Swaps = append(badFacts.Swaps, domain.SwapFact{PoolID: "0x9999999999999999999999999999999999999999"})
				counts["pool"]++
			case 11:
				badFacts.Block.ParentHash = "0x" + strings.Repeat("f", 64)
				counts["parent"]++
			case 12:
				for i := range badFacts.Liquidity {
					if badFacts.Liquidity[i].Kind == "SYNC" {
						badFacts.Liquidity[i].Amount0 = domain.Amount(new(big.Int).Lsh(big.NewInt(1), 112).String())
						break
					}
				}
				counts["v2_reserve_width"]++
			}
			if len(badFacts.Swaps) == 0 && len(badFacts.Liquidity) == 0 {
				// Empty blocks have no state-bearing field to corrupt. The
				// applicable single-point contract mutation is their parent link.
				badFacts.Block.ParentHash = "0x" + strings.Repeat("f", 64)
			}
			if kind == 12 {
				if err := validateV2ParentTransitions(world.snapshot, child, []domain.FactBlock{badFacts}, facts.DecoderVersion); err == nil {
					t.Fatalf("seed=%d step=%d V2 reserve-width mutation was not rejected", seed, step)
				}
			}
			badBatch := rruBatch([]domain.FactBlock{badFacts}, nil)
			if err := badBatch.Validate("BLOCK_COMMIT", child.Reference.Block); err != nil {
				badRejected = true
			} else if err := ValidateRecoveryTransition(world.snapshot, badFacts.Block, badChild.Pools, []domain.FactBlock{badFacts}, facts.DecoderVersion); err != nil {
				badRejected = true
			} else if kind == 3 || kind == 4 {
				if err := badChild.Pools[1].Validate(); err != nil {
					badRejected = true
				}
			}
			if !badRejected {
				t.Fatalf("seed=%d step=%d mutation kind=%d accepted original=%#v bad=%#v", seed, step, kind, res.facts, badFacts)
			}
			world = res.world
			history = append(history, res)
			events = append(events, block.Hash)
			if len(history) >= 4 && r.Intn(4) == 0 {
				n := 2 + r.Intn(3)
				start := len(history) - n
				blocks := make([]domain.FactBlock, n)
				for i := range blocks {
					blocks[i] = history[start+i].facts
				}
				parentWindow := initial
				if start > 0 {
					parentWindow = history[start-1].world
				}
				if err := ValidateRecoveryTransition(parentWindow.snapshot, history[len(history)-1].world.snapshot.Reference.Block, history[len(history)-1].world.snapshot.Pools, blocks, facts.DecoderVersion); err != nil {
					t.Fatalf("seed=%d step=%d events=%s window=%d rejected: %v", seed, step, strings.Join(events, ","), n, err)
				}
				windows++
			}
		}
	}
	if accepted < 24*80 || windows < 100 || multi < 300 || samePoolMulti < 50 || cross0 < 50 || cross1 < 50 || cross2 < 50 || v3Down < 50 || v3Up < 50 || mintIn < 50 || mintOut < 50 || burnIn < 50 || burnOut < 50 || clearedBurns < 50 || crossedAfterClear < 20 {
		t.Fatalf("coverage accepted=%d windows=%d multi=%d samePoolMulti=%d cross0=%d cross1=%d cross2=%d v3Down=%d v3Up=%d mintIn=%d mintOut=%d burnIn=%d burnOut=%d clearedBurns=%d crossedAfterClear=%d mutations=%v", accepted, windows, multi, samePoolMulti, cross0, cross1, cross2, v3Down, v3Up, mintIn, mintOut, burnIn, burnOut, clearedBurns, crossedAfterClear, counts)
	}
	for _, kind := range []string{"price", "tick", "liquidity", "tick_net", "bitmap", "amount", "fee_side", "log_order", "duplicate", "missing", "pool", "parent", "v2_reserve_width"} {
		if counts[kind] < 30 {
			t.Fatalf("mutation %s count=%d", kind, counts[kind])
		}
	}
	t.Logf("facts coverage accepted=%d windows=%d multi=%d samePoolMulti=%d cross0=%d cross1=%d cross2=%d v3Down=%d v3Up=%d mintIn=%d mintOut=%d burnIn=%d burnOut=%d clearedBurns=%d crossedAfterClear=%d mutations=%v", accepted, windows, multi, samePoolMulti, cross0, cross1, cross2, v3Down, v3Up, mintIn, mintOut, burnIn, burnOut, clearedBurns, crossedAfterClear, counts)
}

func TestRandomReorgV2ReserveWidth(t *testing.T) {
	world := rruInitialWorld(t)
	r := rand.New(rand.NewSource(0x52f2))
	for step := 0; step < 100; step++ {
		block := domain.BlockRef{ChainKey: "evm:1", Number: world.snapshot.Reference.Block.Number + 1, Hash: fmt.Sprintf("0x%064x", step+900), ParentHash: world.snapshot.Reference.Block.Hash, TimestampMS: world.snapshot.Reference.Block.TimestampMS + 1000}
		res, err := rruBlock(world, block, r)
		if err != nil {
			t.Fatal(err)
		}
		for _, event := range res.facts.Liquidity {
			if event.Kind != "SYNC" {
				continue
			}
			bad := rruCloneFacts(res.facts)
			for i := range bad.Liquidity {
				if bad.Liquidity[i].Kind == "SYNC" {
					bad.Liquidity[i].Amount0 = domain.Amount(new(big.Int).Lsh(big.NewInt(1), 112).String())
					break
				}
			}
			child := clone(res.world.snapshot)
			for i := range child.Pools {
				if child.Pools[i].V2 == nil || child.Pools[i].V2.Swap == nil {
					continue
				}
				huge := domain.Amount(new(big.Int).Lsh(big.NewInt(1), 112).String())
				child.Pools[i].Reserve0 = huge
				child.Pools[i].V2.Swap.RawBalance0 = huge
			}
			onlySync := domain.FactBlock{Block: bad.Block}
			for _, liquidity := range bad.Liquidity {
				if liquidity.Kind == "SYNC" {
					onlySync.Liquidity = append(onlySync.Liquidity, liquidity)
				}
			}
			if err := validateV2ParentTransitions(world.snapshot, child, []domain.FactBlock{onlySync}, rruDecoder()); err == nil {
				t.Fatalf("step=%d V2 reserve-width mutation was accepted", step)
			}
			return
		}
		world = res.world
	}
	t.Fatal("generator did not produce a V2 Sync")
}

type rruPersistentAction struct {
	reorg, reopen, barrier, precommit bool
	depth                             int
	badKind                           int
}

func rruPersistentBadKind(seed int64, depth int) int {
	if depth == 1 {
		return []int{0, 1, 4}[int(seed)%3]
	}
	if depth == 2 {
		return []int{2, 3, 0, 1, 4}[int(seed)%5]
	}
	if depth == 3 {
		return []int{5, 2, 3, 0, 1, 4}[int(seed)%6]
	}
	return []int{5, 2, 3, 0, 1, 4}[(int(seed)+1)%6]
}

func rruPersistentPlan(seed int64) []rruPersistentAction {
	r := rand.New(rand.NewSource(seed + 0x9100))
	plan := make([]rruPersistentAction, 40)
	plan[4].reopen = true
	positions := []int{10 + r.Intn(2), 19 + r.Intn(2), 28 + r.Intn(2), 36 + r.Intn(2)}
	for i, step := range positions {
		depth := 1 + (int(seed)+i)%4
		plan[step] = rruPersistentAction{reorg: true, depth: depth, badKind: rruPersistentBadKind(seed, depth)}
		if i == int(seed%4) {
			plan[step].barrier = true
		}
		if i == int((seed+1)%4) {
			plan[step].precommit = true
		}
	}
	return plan
}

func rruPersistentPlanSignature(plan []rruPersistentAction) string {
	var b strings.Builder
	for i, action := range plan {
		fmt.Fprintf(&b, "%d:%t:%d:%d:%t:%t:%t;", i, action.reorg, action.depth, action.badKind, action.reopen, action.barrier, action.precommit)
	}
	return b.String()
}

func rruCopyBatch(batch *domain.FactBatch) *domain.FactBatch {
	copyBatch := *batch
	copyBatch.Blocks = make([]domain.FactBlock, len(batch.Blocks))
	for i := range batch.Blocks {
		copyBatch.Blocks[i] = rruCloneFacts(batch.Blocks[i])
	}
	copyBatch.RevertedBlocks = append([]domain.BlockRef(nil), batch.RevertedBlocks...)
	return &copyBatch
}

func rruBadReorgBatch(batch *domain.FactBatch, variant int) (*domain.FactBatch, bool) {
	bad := rruCopyBatch(batch)
	switch variant % 6 {
	case 0:
		bad.RevertedBlocks = nil
	case 1:
		if len(bad.RevertedBlocks) == 0 {
			return bad, false
		}
		bad.RevertedBlocks[0].Hash = "0x" + strings.Repeat("f", 64)
	case 2:
		if len(bad.RevertedBlocks) < 2 {
			return bad, false
		}
		for i, j := 0, len(bad.RevertedBlocks)-1; i < j; i, j = i+1, j-1 {
			bad.RevertedBlocks[i], bad.RevertedBlocks[j] = bad.RevertedBlocks[j], bad.RevertedBlocks[i]
		}
	case 3:
		if len(bad.RevertedBlocks) < 2 {
			return bad, false
		}
		bad.RevertedBlocks = bad.RevertedBlocks[:len(bad.RevertedBlocks)-1]
	case 4:
		bad.RevertedBlocks = append(bad.RevertedBlocks, domain.BlockRef{ChainKey: "evm:1", Number: 1, Hash: "0x" + strings.Repeat("e", 64)})
	case 5:
		if len(bad.RevertedBlocks) < 3 {
			return bad, false
		}
		bad.RevertedBlocks[1].Hash = "0x" + strings.Repeat("d", 64)
	default:
		return bad, false
	}
	return bad, true
}

func TestRandomReorgUnifiedPersistentFacts(t *testing.T) {
	var totalReorg, totalReorgFacts, totalReopen, totalBarrier, totalPrecommit, totalOverWindow, totalOldReplay, totalOldReplayAfterReopen int
	var depths [4]int
	var badKinds [6]int
	for seed := int64(0); seed < 8; seed++ {
		plan := rruPersistentPlan(seed)
		if got := rruPersistentPlanSignature(plan); got != rruPersistentPlanSignature(rruPersistentPlan(seed)) {
			t.Fatalf("seed=%d persistent plan is not reproducible", seed)
		}
		r := rand.New(rand.NewSource(seed + 0x9100))
		world := rruInitialWorld(t)
		dir := t.TempDir()
		store, err := Open(dir, "chain-parser-go", 1, 4)
		if err != nil {
			t.Fatal(err)
		}
		history := map[string]*rruWorld{world.snapshot.Reference.Block.Hash: world.clone()}
		factsByHash := make(map[string]domain.FactBlock)
		reopened := false
		events := []string{"baseline"}
		if err = store.InstallBaseline(world.snapshot); err != nil {
			t.Fatal(err)
		}
		seedReorgs, seedReopen := 0, 0
		seedDepths := [4]int{}
		seedDepthSeq := make([]int, 0, 4)
		for step, action := range plan {
			if action.reopen {
				if err = store.Close(); err != nil {
					t.Fatal(err)
				}
				store, err = Open(dir, "chain-parser-go", 1, 4)
				if err != nil {
					t.Fatal(err)
				}
				persisted, readErr := rruPersistedCurrent(store)
				if readErr != nil || !reflect.DeepEqual(persisted, world.snapshot) {
					t.Fatalf("seed=%d reopen mismatch", seed)
				}
				resumed := world.snapshot
				resumed.Reference.OnlineGeneration++
				resumed.Reference.WriterEpoch++
				resumed.Reference.JournalSeq++
				if err = store.InstallBaseline(resumed); err != nil {
					t.Fatal(err)
				}
				world = world.clone()
				world.snapshot = resumed
				history[world.snapshot.Reference.Block.Hash] = world.clone()
				seedReopen++
				totalReopen++
				reopened = true
				events = append(events, "reopen")
			}
			if action.reorg {
				oldTip := world
				ancestor := world
				for i := 0; i < action.depth; i++ {
					parent, undoErr := store.UndoParent(ancestor.snapshot)
					if undoErr != nil {
						t.Fatalf("seed=%d depth=%d undo: %v", seed, action.depth, undoErr)
					}
					ancestor = history[parent.Reference.Block.Hash]
				}
				begin := world.snapshot
				begin.Reference.CanonicalEpoch++
				begin.Reference.JournalSeq++
				if err = store.ApplyLocal(journal.Unit{Kind: "REORG_BEGIN", Snapshot: begin}); err != nil {
					t.Fatal(err)
				}
				if action.barrier {
					if err = store.Close(); err != nil {
						t.Fatal(err)
					}
					store, err = Open(dir, "chain-parser-go", 1, 4)
					if err != nil || !store.ReorgPending() {
						t.Fatalf("seed=%d barrier reopen failed", seed)
					}
					totalBarrier++
				}
				anchor := ancestor.clone()
				anchor.snapshot.Reference = begin.Reference
				anchor.snapshot.Reference.JournalSeq++
				anchor.snapshot.Reference.Block = ancestor.snapshot.Reference.Block
				if seedReorgs == 0 {
					tooFar := anchor.clone()
					tooFar.snapshot.Reference.Block.Number = begin.Reference.Block.Number - 5
					before := store.DurableRef()
					if err = store.StageReorg([]domain.Snapshot{tooFar.snapshot}, 32<<20); err == nil || store.DurableRef() != before || !store.ReorgPending() {
						t.Fatalf("seed=%d over-window accepted", seed)
					}
					totalOverWindow++
				}
				branch := []*rruWorld{anchor}
				branchFacts := make([]domain.FactBlock, 0, action.depth)
				for i := 0; i < action.depth; i++ {
					parent := branch[len(branch)-1]
					block := domain.BlockRef{ChainKey: "evm:1", Number: parent.snapshot.Reference.Block.Number + 1, Hash: fmt.Sprintf("0x%064x", uint64(seed)*100000+uint64(step)*10+uint64(i)+9000), ParentHash: parent.snapshot.Reference.Block.Hash, TimestampMS: parent.snapshot.Reference.Block.TimestampMS + 1000}
					res, genErr := rruBlock(parent, block, r)
					if genErr != nil {
						t.Fatalf("seed=%d branch: %v", seed, genErr)
					}
					res.world.snapshot.Reference = anchor.snapshot.Reference
					res.world.snapshot.Reference.Block = block
					branch = append(branch, res.world)
					branchFacts = append(branchFacts, res.facts)
					factsByHash[block.Hash] = res.facts
				}
				branchSnapshots := make([]domain.Snapshot, len(branch))
				for i := range branch {
					branchSnapshots[i] = branch[i].snapshot
				}
				if err = store.StageReorg(branchSnapshots, 32<<20); err != nil {
					t.Fatal(err)
				}
				if action.precommit {
					if err = store.Close(); err != nil {
						t.Fatal(err)
					}
					store, err = Open(dir, "chain-parser-go", 1, 4)
					if err != nil || !store.ReorgPending() {
						t.Fatalf("seed=%d precommit reopen failed", seed)
					}
					totalPrecommit++
				}
				reverted := make([]domain.BlockRef, 0, action.depth)
				cursor := oldTip
				for i := 0; i < action.depth; i++ {
					reverted = append(reverted, cursor.snapshot.Reference.Block)
					cursor = history[cursor.snapshot.Reference.Block.ParentHash]
				}
				batch := rruBatch(branchFacts, reverted)
				bad, applied := rruBadReorgBatch(batch, action.badKind)
				if !applied {
					t.Fatalf("seed=%d reorg=%d bad kind=%d was not applicable at depth=%d", seed, seedReorgs, action.badKind, action.depth)
				}
				badKinds[action.badKind]++
				beforeRef := store.DurableRef()
				beforeState, _ := rruPersistedCurrent(store)
				if err = store.ApplyLocal(journal.Unit{Kind: "REORG_COMMIT", Snapshot: branchSnapshots[len(branchSnapshots)-1], NormalizedFacts: bad}); err == nil || !store.ReorgPending() {
					var got domain.BlockRef
					if len(bad.RevertedBlocks) > 0 {
						got = bad.RevertedBlocks[0]
					}
					t.Fatalf("seed=%d bad reorg accepted variant=%d want=%v got=%v err=%v", seed, seedReorgs+1, begin.Reference.Block, got, err)
				}
				afterState, _ := rruPersistedCurrent(store)
				if store.DurableRef() != beforeRef || !reflect.DeepEqual(beforeState, afterState) {
					t.Fatalf("seed=%d bad reorg changed state", seed)
				}
				badFactsOnly := rruCopyBatch(batch)
				if !rruTamperReorgFacts(badFactsOnly) {
					t.Fatalf("seed=%d could not create reorg fact mutation", seed)
				}
				beforeFactRef := store.DurableRef()
				beforeFactState, _ := rruPersistedCurrent(store)
				if err = store.ApplyLocal(journal.Unit{Kind: "REORG_COMMIT", Snapshot: branchSnapshots[len(branchSnapshots)-1], NormalizedFacts: badFactsOnly}); err == nil || !store.ReorgPending() {
					t.Fatalf("seed=%d bad reorg facts accepted", seed)
				}
				afterFactState, _ := rruPersistedCurrent(store)
				if store.DurableRef() != beforeFactRef || !reflect.DeepEqual(beforeFactState, afterFactState) {
					t.Fatalf("seed=%d bad reorg facts changed state", seed)
				}
				badSnapshot := branchSnapshots[len(branchSnapshots)-1]
				switch seedReorgs % 4 {
				case 0:
					badSnapshot.Reference.CanonicalEpoch++
				case 1:
					badSnapshot.Reference.OnlineGeneration++
				case 2:
					badSnapshot.Reference.WriterEpoch++
				default:
					badSnapshot.Reference.JournalSeq++
				}
				beforeEpochRef := store.DurableRef()
				if err = store.ApplyLocal(journal.Unit{Kind: "REORG_COMMIT", Snapshot: badSnapshot, NormalizedFacts: batch}); err == nil || !store.ReorgPending() {
					t.Fatalf("seed=%d bad reference accepted", seed)
				}
				if store.DurableRef() != beforeEpochRef {
					t.Fatalf("seed=%d bad reference changed durable state", seed)
				}
				if err = store.ApplyLocal(journal.Unit{Kind: "REORG_COMMIT", Snapshot: branchSnapshots[len(branchSnapshots)-1], NormalizedFacts: batch}); err != nil {
					t.Fatal(err)
				}
				branchBlocks := make([]domain.BlockRef, 0, len(branchSnapshots)-1)
				for _, snapshot := range branchSnapshots[1:] {
					branchBlocks = append(branchBlocks, snapshot.Reference.Block)
				}
				if err = rruAssertRecord(store, begin.Reference.JournalSeq, "REORG_COMMIT", batch, branchBlocks); err != nil {
					t.Fatalf("seed=%d reorg record: %v", seed, err)
				}
				world = branch[len(branch)-1]
				history[world.snapshot.Reference.Block.Hash] = world.clone()
				for i := 1; i < len(branch); i++ {
					history[branch[i].snapshot.Reference.Block.Hash] = branch[i].clone()
				}
				oldFact, ok := factsByHash[oldTip.snapshot.Reference.Block.Hash]
				if !ok {
					t.Fatalf("seed=%d missing old branch facts for %s", seed, oldTip.snapshot.Reference.Block.Hash)
				}
				beforeReplayRef := store.DurableRef()
				beforeReplayState, _ := rruPersistedCurrent(store)
				beforeReplayMemory := clone(*store.current)
				replayBatch := rruBatch([]domain.FactBlock{oldFact}, nil)
				if err = store.ApplyLocal(journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: oldTip.snapshot, NormalizedFacts: replayBatch}); err == nil {
					t.Fatalf("seed=%d old branch BLOCK_COMMIT replay accepted", seed)
				}
				afterReplayState, _ := rruPersistedCurrent(store)
				if store.DurableRef() != beforeReplayRef || !reflect.DeepEqual(beforeReplayState, afterReplayState) || !reflect.DeepEqual(beforeReplayMemory, *store.current) {
					t.Fatalf("seed=%d old branch replay changed state", seed)
				}
				totalOldReplay++
				if reopened {
					totalOldReplayAfterReopen++
				}
				seedReorgs++
				totalReorg++
				totalReorgFacts++
				seedDepths[action.depth-1]++
				seedDepthSeq = append(seedDepthSeq, action.depth)
				depths[action.depth-1]++
				continue
			}
			block := domain.BlockRef{ChainKey: "evm:1", Number: world.snapshot.Reference.Block.Number + 1, Hash: fmt.Sprintf("0x%064x", uint64(seed)*100000+uint64(step)+1000), ParentHash: world.snapshot.Reference.Block.Hash, TimestampMS: world.snapshot.Reference.Block.TimestampMS + 1000}
			res, genErr := rruBlock(world, block, r)
			if genErr != nil {
				t.Fatalf("seed=%d block: %v", seed, genErr)
			}
			previousSeq := world.snapshot.Reference.JournalSeq
			factsBatch := rruBatch([]domain.FactBlock{res.facts}, nil)
			badFacts := rruCopyBatch(factsBatch)
			mutated := false
			for i := range badFacts.Blocks[0].Swaps {
				if badFacts.Blocks[0].Swaps[i].Concentrated != nil {
					badFacts.Blocks[0].Swaps[i].Concentrated.SqrtPriceX96 = "1"
					mutated = true
					break
				}
			}
			if !mutated && len(badFacts.Blocks[0].Liquidity) > 0 {
				badFacts.Blocks[0].Liquidity[0].Amount0 = domain.Amount(new(big.Int).Add(badFacts.Blocks[0].Liquidity[0].Amount0.Big(), big.NewInt(1)).String())
				mutated = true
			}
			if !mutated {
				badFacts.Blocks[0].Block.ParentHash = "0x" + strings.Repeat("f", 64)
			}
			beforeRef := store.DurableRef()
			beforeState, _ := rruPersistedCurrent(store)
			if err = store.ApplyLocal(journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: res.world.snapshot, NormalizedFacts: badFacts}); err == nil {
				t.Fatalf("seed=%d bad block accepted", seed)
			}
			afterState, _ := rruPersistedCurrent(store)
			if store.DurableRef() != beforeRef || !reflect.DeepEqual(beforeState, afterState) {
				t.Fatalf("seed=%d bad block changed state", seed)
			}
			if err = store.ApplyLocal(journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: res.world.snapshot, NormalizedFacts: factsBatch}); err != nil {
				t.Fatal(err)
			}
			if err = rruAssertRecord(store, previousSeq, "BLOCK_COMMIT", factsBatch, []domain.BlockRef{block}); err != nil {
				t.Fatalf("seed=%d block record: %v", seed, err)
			}
			world = res.world
			history[world.snapshot.Reference.Block.Hash] = world.clone()
			factsByHash[block.Hash] = res.facts
		}
		if seedReorgs < 3 || seedReopen < 1 {
			t.Fatalf("seed=%d reorgs=%d reopen=%d depths=%v events=%s", seed, seedReorgs, seedReopen, seedDepths, strings.Join(events, ","))
		}
		t.Logf("seed=%d reorgs=%d depthSequence=%v depthCounts=%v reopen=%d", seed, seedReorgs, seedDepthSeq, seedDepths, seedReopen)
		if err = store.Close(); err != nil {
			t.Fatal(err)
		}
	}
	for kind, count := range badKinds {
		if count < 3 {
			t.Fatalf("persistent bad reorg kind=%d count=%d counts=%v", kind, count, badKinds)
		}
	}
	if totalReorg < 24 || totalReorgFacts < 20 || totalReopen < 8 || totalBarrier < 3 || totalPrecommit < 3 || totalOverWindow < 3 || totalOldReplay < 24 || totalOldReplayAfterReopen < 1 || depths[0] < 3 || depths[1] < 3 || depths[2] < 3 || depths[3] < 3 {
		t.Fatalf("persistent coverage reorg=%d facts=%d reopen=%d barrier=%d precommit=%d over=%d oldReplay=%d oldReplayAfterReopen=%d depths=%v badKinds=%v", totalReorg, totalReorgFacts, totalReopen, totalBarrier, totalPrecommit, totalOverWindow, totalOldReplay, totalOldReplayAfterReopen, depths, badKinds)
	}
	t.Logf("persistent coverage reorg=%d facts=%d reopen=%d barrier=%d precommit=%d over=%d oldReplay=%d oldReplayAfterReopen=%d depths=%v badKinds=%v", totalReorg, totalReorgFacts, totalReopen, totalBarrier, totalPrecommit, totalOverWindow, totalOldReplay, totalOldReplayAfterReopen, depths, badKinds)
}

func TestSettlementReorgFacts(t *testing.T) {
	t.Parallel()
	rruSeedGate <- struct{}{}
	defer func() { <-rruSeedGate }()
	baseWorld := rruInitialWorld(t)
	rruSetChain(&baseWorld.snapshot, "evm:43114")
	base := baseWorld.snapshot
	store, err := Open(t.TempDir(), "chain-parser-go", 1, 4)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	if err = store.InstallBaseline(base); err != nil {
		t.Fatal(err)
	}
	oldBlock := domain.BlockRef{ChainKey: "evm:43114", Number: base.Reference.Block.Number + 1, Hash: "0x" + strings.Repeat("b", 64), ParentHash: base.Reference.Block.Hash, TimestampMS: base.Reference.Block.TimestampMS + 1000}
	generateFactful := func(parent *rruWorld, block domain.BlockRef, seed int64) rruBlockResult {
		for attempt := int64(0); attempt < 100; attempt++ {
			result, generateErr := rruBlock(parent.clone(), block, rand.New(rand.NewSource(seed+attempt)))
			if generateErr != nil {
				continue
			}
			onlyV3 := true
			for _, swap := range result.facts.Swaps {
				if swap.PoolID != rruV3PoolID {
					onlyV3 = false
				}
			}
			for _, liquidity := range result.facts.Liquidity {
				if liquidity.PoolID != rruV3PoolID {
					onlyV3 = false
				}
			}
			if onlyV3 && len(result.facts.Swaps) > 0 && len(result.facts.Liquidity) > 0 {
				return result
			}
		}
		t.Fatalf("could not generate factful settlement block %d", block.Number)
		return rruBlockResult{}
	}
	oldResult := generateFactful(baseWorld, oldBlock, 0x43114001)
	rruSetChain(&oldResult.world.snapshot, "evm:43114")
	old := oldResult.world.snapshot
	oldFacts := rruBatch([]domain.FactBlock{oldResult.facts}, nil)
	oldFacts.DecoderVersion = rruSettlementDecoder()
	if err = store.ApplyLocal(journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: old, NormalizedFacts: oldFacts}); err != nil {
		t.Fatalf("settlement old block: %v", err)
	}
	begin := clone(old)
	begin.Reference.CanonicalEpoch++
	begin.Reference.JournalSeq++
	if err = store.ApplyLocal(journal.Unit{Kind: "REORG_BEGIN", Snapshot: begin}); err != nil {
		t.Fatalf("settlement reorg begin: %v", err)
	}
	anchor := clone(base)
	anchor.Reference = begin.Reference
	anchor.Reference.JournalSeq++
	anchor.Reference.Block = base.Reference.Block
	newBlock := domain.BlockRef{ChainKey: "evm:43114", Number: base.Reference.Block.Number + 1, Hash: "0x" + strings.Repeat("c", 64), ParentHash: base.Reference.Block.Hash, TimestampMS: base.Reference.Block.TimestampMS + 1000}
	newResult := generateFactful(baseWorld, newBlock, 0x43114077)
	rruSetChain(&newResult.world.snapshot, "evm:43114")
	child := newResult.world.snapshot
	child.Reference = anchor.Reference
	child.Reference.Block = newBlock
	branch := []domain.Snapshot{anchor, child}
	facts := rruBatch([]domain.FactBlock{newResult.facts}, []domain.BlockRef{oldBlock})
	facts.DecoderVersion = rruSettlementDecoder()
	if len(oldFacts.Blocks[0].Swaps) == 0 || len(oldFacts.Blocks[0].Liquidity) == 0 || len(facts.Blocks[0].Swaps) == 0 || len(facts.Blocks[0].Liquidity) == 0 || reflect.DeepEqual(oldFacts.Blocks[0], facts.Blocks[0]) {
		t.Fatal("settlement branches did not produce distinct swap and liquidity facts")
	}
	if err = store.StageSettlementReorg(branch, facts, 32<<20); err != nil {
		t.Fatalf("settlement stage: %v", err)
	}
	badFacts := rruCopyBatch(facts)
	settlementTampered := false
	for i := range badFacts.Blocks[0].Liquidity {
		if badFacts.Blocks[0].Liquidity[i].Concentrated != nil {
			badFacts.Blocks[0].Liquidity[i].Amount0 = domain.Amount(new(big.Int).Add(badFacts.Blocks[0].Liquidity[i].Amount0.Big(), big.NewInt(1)).String())
			settlementTampered = true
			break
		}
	}
	if !settlementTampered {
		for i := range badFacts.Blocks[0].Swaps {
			badFacts.Blocks[0].Swaps[i].Amount0In = domain.Amount(new(big.Int).Add(badFacts.Blocks[0].Swaps[i].Amount0In.Big(), big.NewInt(1)).String())
			settlementTampered = true
			break
		}
	}
	if !settlementTampered {
		t.Fatal("could not tamper settlement facts")
	}
	beforeRef := store.DurableRef()
	beforeState, _ := rruPersistedCurrent(store)
	var beforeMemory *domain.Snapshot
	if store.current != nil {
		memory := clone(*store.current)
		beforeMemory = &memory
	}
	if err = store.ApplyLocal(journal.Unit{Kind: "REORG_COMMIT", Snapshot: child, NormalizedFacts: badFacts}); err == nil || !store.ReorgPending() {
		t.Fatal("tampered settlement facts accepted")
	}
	afterState, _ := rruPersistedCurrent(store)
	if store.DurableRef() != beforeRef || !reflect.DeepEqual(beforeState, afterState) || beforeMemory == nil && store.current != nil || beforeMemory != nil && (store.current == nil || !reflect.DeepEqual(*beforeMemory, *store.current)) {
		t.Fatal("tampered settlement facts changed state")
	}
	if err = (journal.Unit{Kind: "REORG_COMMIT", Snapshot: child, NormalizedFacts: facts}).ValidateFacts(); err != nil {
		t.Fatalf("settlement unit facts: %v", err)
	}
	if err = store.ApplyLocal(journal.Unit{Kind: "REORG_COMMIT", Snapshot: child, NormalizedFacts: facts}); err != nil {
		t.Fatalf("settlement reorg commit: %v", err)
	}
	persisted, err := rruPersistedCurrent(store)
	if err != nil || !reflect.DeepEqual(persisted, child) || !reflect.DeepEqual(*store.current, child) {
		t.Fatalf("settlement current mismatch err=%v", err)
	}
	if err = rruAssertRecord(store, begin.Reference.JournalSeq, "REORG_COMMIT", facts, []domain.BlockRef{newBlock}); err != nil {
		t.Fatalf("settlement record: %v", err)
	}
}

func TestRecordPreservesLiquidityFacts(t *testing.T) {
	world := rruInitialWorld(t)
	store, err := Open(t.TempDir(), "chain-parser-go", 1, 4)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	if err = store.InstallBaseline(world.snapshot); err != nil {
		t.Fatal(err)
	}
	var result rruBlockResult
	for salt := int64(1); ; salt++ {
		block := domain.BlockRef{ChainKey: "evm:1", Number: world.snapshot.Reference.Block.Number + 1, Hash: fmt.Sprintf("0x%064x", salt), ParentHash: world.snapshot.Reference.Block.Hash, TimestampMS: world.snapshot.Reference.Block.TimestampMS + 1000}
		candidate, genErr := rruBlock(world, block, rand.New(rand.NewSource(salt)))
		if genErr != nil {
			t.Fatal(genErr)
		}
		if len(candidate.facts.Liquidity) > 0 {
			result = candidate
			break
		}
	}
	previous := world.snapshot.Reference.JournalSeq
	facts := rruBatch([]domain.FactBlock{result.facts}, nil)
	if err = store.ApplyLocal(journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: result.world.snapshot, NormalizedFacts: facts}); err != nil {
		t.Fatal(err)
	}
	if err = rruAssertRecord(store, previous, "BLOCK_COMMIT", facts, []domain.BlockRef{result.facts.Block}); err != nil {
		t.Fatalf("normalized liquidity fact was not retained: %v", err)
	}
}
