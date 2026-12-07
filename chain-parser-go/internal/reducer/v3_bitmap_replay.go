package reducer

import (
	"errors"
	"math/big"

	"xone/chain-parser-go/internal/domain"
)

type v3ReplayBitmap struct {
	parent              *domain.V3State
	firstWord, lastWord int32
	words               map[int32]*big.Int
	ticks               map[int32]*domain.V3TickLiquidity
	empty               big.Int
}

func newV3ReplayBitmap(parent *domain.V3State) *v3ReplayBitmap {
	if len(parent.TickWords) == 0 {
		return nil
	}
	bitmap := newCoveredV3ReplayBitmap(parent, parent.TickWords[0].WordPos, parent.TickWords[len(parent.TickWords)-1].WordPos)
	for _, word := range parent.TickWords {
		bitmap.words[word.WordPos] = word.Bitmap.Big()
	}
	return bitmap
}

func newCoveredV3ReplayBitmap(parent *domain.V3State, first, last int32) *v3ReplayBitmap {
	return &v3ReplayBitmap{
		parent: parent, firstWord: first, lastWord: last,
		words: make(map[int32]*big.Int, len(parent.TickWords)), ticks: make(map[int32]*domain.V3TickLiquidity),
	}
}

func (b *v3ReplayBitmap) word(compressed int32) *big.Int {
	index := compressed >> 8
	if index < b.firstWord || index > b.lastWord {
		return nil
	}
	if word := b.words[index]; word != nil {
		return word
	}
	return &b.empty
}

func (b *v3ReplayBitmap) position(tick int32) (*domain.V3TickLiquidity, error) {
	if state := b.ticks[tick]; state != nil {
		return state, nil
	}
	state, err := b.parent.PositionTickLiquidity(tick)
	if err != nil {
		return nil, err
	}
	b.ticks[tick] = state
	return state, nil
}

func (b *v3ReplayBitmap) applyPosition(tick int32, delta *big.Int, upper bool) error {
	compressed := tick / b.parent.TickSpacing
	word := b.word(compressed)
	if tick%b.parent.TickSpacing != 0 || word == nil {
		return nil
	}
	state, err := b.position(tick)
	if err != nil {
		return err
	}
	if !state.Apply(delta, upper) {
		return errors.New("V3_PARENT_TICK_LIQUIDITY_WIDTH")
	}
	var initialized uint
	if state.Initialized() {
		initialized = 1
	}
	if word == &b.empty {
		word = new(big.Int)
		b.words[compressed>>8] = word
	}
	word.SetBit(word, int(compressed&255), initialized)
	return nil
}

// The original bitmap search also stops at the far end of an empty word.
// That step still matters for integer rounding and fees.
func (b *v3ReplayBitmap) nextBoundary(compressed int32, zeroForOne bool) (tick int32, initialized, covered bool) {
	if !zeroForOne {
		compressed++
	}
	word := b.word(compressed)
	if word == nil {
		return 0, false, false
	}
	bit := uint(compressed & 255)
	boundary := compressed &^ 255
	if zeroForOne {
		mask := new(big.Int).Lsh(big.NewInt(1), bit+1)
		mask.Sub(mask, big.NewInt(1)).And(mask, word)
		if mask.Sign() != 0 {
			boundary += int32(mask.BitLen() - 1)
			initialized = true
		}
	} else {
		masked := new(big.Int).Rsh(word, bit)
		if masked.Sign() != 0 {
			boundary += int32(bit + masked.TrailingZeroBits())
			initialized = true
		} else {
			boundary += 255
		}
	}
	position := int64(boundary) * int64(b.parent.TickSpacing)
	clamped := max(int64(domain.MinV3Tick), min(int64(domain.MaxV3Tick), position))
	return int32(clamped), initialized && position == clamped, true
}

func (r *v3SwapReplay) validateCrossingAmounts(fact domain.SwapFact) error {
	end := fact.Concentrated.SqrtPriceX96.Big()
	endTick := fact.Concentrated.Tick
	zeroForOne := endTick < r.tick
	if priceOrder := end.Cmp(r.price); zeroForOne && priceOrder > 0 || !zeroForOne && priceOrder < 0 {
		return errV3StepAmount
	}
	inputSide := 1
	if zeroForOne {
		inputSide = 0
	}
	input, output, err := v3DirectionalAmounts(fact, inputSide)
	if err != nil {
		return err
	}
	price, tick := r.price, r.tick
	liquidity := new(big.Int).Set(r.liquidity)
	// Each crossed boundary advances at least one compressed tick. Coverage
	// bounds the replay without borrowing the router's per-order step limit.
	for steps := 0; steps <= r.width; steps++ {
		boundary, initialized, known := r.bitmap.nextBoundary(r.compressed(tick), zeroForOne)
		if !known {
			if r.compressed(tick) == r.compressed(endTick) {
				return validateV3FinalStep(price, end, liquidity, r.feePips, inputSide, input, output)
			}
			return errV3StepAmount
		}
		boundaryPrice, err := domain.SqrtRatioAtTick(boundary)
		if err != nil {
			return err
		}
		order := end.Cmp(boundaryPrice)
		if zeroForOne && order > 0 || !zeroForOne && order < 0 {
			return validateV3FinalStep(price, end, liquidity, r.feePips, inputSide, input, output)
		}
		before := new(big.Int).Set(liquidity)
		if initialized {
			state, err := r.bitmap.position(boundary)
			if err != nil {
				return err
			}
			state.Cross(liquidity, zeroForOne)
			if liquidity.Sign() < 0 || liquidity.BitLen() > 128 {
				return errors.New("V3_ACTIVE_LIQUIDITY_WIDTH")
			}
		}
		tick = boundary
		if zeroForOne {
			tick--
		}
		gross, received := v3StepAmounts(price, boundaryPrice, before, r.feePips, inputSide)
		if order == 0 {
			if tick != endTick {
				return errors.New("V3_SWAP_CROSSING_TICK_MISMATCH")
			}
			if input.Cmp(gross) <= 0 {
				return validateV3FinalStep(price, end, before, r.feePips, inputSide, input, output)
			}
			if output.Cmp(received) != 0 {
				return errV3StepAmount
			}
			// ExactIn can reach the boundary and spend fee dust in the next
			// tick without moving price again.
			input.Sub(input, gross)
			return validateV3FinalStep(end, end, liquidity, r.feePips, inputSide, input, new(big.Int))
		}
		input.Sub(input, gross)
		output.Sub(output, received)
		if input.Sign() < 0 || output.Sign() < 0 {
			return errV3StepAmount
		}
		price = boundaryPrice
	}
	return errV3StepAmount
}
