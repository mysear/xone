package reducer

import (
	"errors"
	"math/big"

	"xone/chain-parser-go/internal/domain"
)

var errV3StepAmount = errors.New("V3_SWAP_STEP_AMOUNT_MISMATCH")
var errV3PositionAmount = errors.New("V3_POSITION_AMOUNT_MISMATCH")

func v3DirectionalAmounts(swap domain.SwapFact, inputSide int) (input, output *big.Int, err error) {
	inputs := [2]*big.Int{swap.Amount0In.Big(), swap.Amount1In.Big()}
	outputs := [2]*big.Int{swap.Amount0Out.Big(), swap.Amount1Out.Big()}
	for side := range inputs {
		if inputs[side] == nil || outputs[side] == nil || inputs[side].Sign() < 0 || outputs[side].Sign() < 0 {
			return nil, nil, errV3StepAmount
		}
	}
	if inputs[1-inputSide].Sign() != 0 || outputs[inputSide].Sign() != 0 {
		return nil, nil, errV3StepAmount
	}
	return inputs[inputSide], outputs[1-inputSide], nil
}

func validateV3SwapStep(start, end, liquidity *big.Int, feePips uint64, swap domain.SwapFact) error {
	inputSide := 1
	if order := end.Cmp(start); order < 0 || order == 0 && swap.Amount0In != "0" {
		inputSide = 0
	}
	input, output, err := v3DirectionalAmounts(swap, inputSide)
	if err != nil {
		return err
	}
	return validateV3FinalStep(start, end, liquidity, feePips, inputSide, input, output)
}

// Amounts for a step that reaches its target, before any ExactOut cap.
func v3StepAmounts(start, end, liquidity *big.Int, feePips uint64, inputSide int) (gross, output *big.Int) {
	scaled := v3ScaledDistance(start, end, liquidity)
	numerator, denominator := v3AmountFraction(start, end, scaled, inputSide)
	netInput := v3CeilQuotient(numerator, denominator)
	numerator, denominator = v3AmountFraction(start, end, scaled, 1-inputSide)
	output = new(big.Int).Quo(numerator, denominator)
	gross = v3CeilQuotient(netInput.Mul(netInput, big.NewInt(1_000_000)), big.NewInt(int64(1_000_000-feePips)))
	return gross, output
}

func v3ScaledDistance(start, end, liquidity *big.Int) *big.Int {
	distance := new(big.Int).Abs(new(big.Int).Sub(end, start))
	return distance.Mul(distance, liquidity)
}

func v3AmountFraction(start, end, scaled *big.Int, side int) (numerator, denominator *big.Int) {
	if side == 0 {
		return new(big.Int).Lsh(scaled, 96), new(big.Int).Mul(start, end)
	}
	return scaled, new(big.Int).Lsh(big.NewInt(1), 96)
}

func validateV3PositionAmounts(price *big.Int, tick int32, event domain.LiquidityFact) error {
	change := event.Concentrated
	liquidity := change.Liquidity.Big()
	mint := event.Kind == "MINT"
	if liquidity == nil || liquidity.Sign() < 0 || liquidity.BitLen() > 127 || (mint && liquidity.Sign() == 0) {
		return errV3PositionAmount
	}
	lower, err := domain.SqrtRatioAtTick(change.TickLower)
	if err != nil {
		return err
	}
	upper, err := domain.SqrtRatioAtTick(change.TickUpper)
	if err != nil {
		return err
	}
	// The signed position delta rounds up for Mint and down for Burn.
	amount := func(start, end *big.Int, side int) *big.Int {
		numerator, denominator := v3AmountFraction(start, end, v3ScaledDistance(start, end, liquidity), side)
		if mint {
			return v3CeilQuotient(numerator, denominator)
		}
		return numerator.Quo(numerator, denominator)
	}
	amount0, amount1 := new(big.Int), new(big.Int)
	switch {
	case tick < change.TickLower:
		amount0 = amount(lower, upper, 0)
	case tick < change.TickUpper:
		if price.Sign() <= 0 {
			return errV3PositionAmount
		}
		amount0, amount1 = amount(price, upper, 0), amount(lower, price, 1)
	default:
		amount1 = amount(lower, upper, 1)
	}
	if event.Amount0.String() != amount0.String() || event.Amount1.String() != amount1.String() {
		return errV3PositionAmount
	}
	return nil
}

// A Swap log does not disclose the request mode or the caller's price limit.
func validateV3FinalStep(start, end, liquidity *big.Int, feePips uint64, inputSide int, input, output *big.Int) error {
	if liquidity.Sign() == 0 {
		if input.Sign() == 0 && output.Sign() == 0 {
			return nil
		}
		return errV3StepAmount
	}
	minInput, maxOutput := v3StepAmounts(start, end, liquidity, feePips, inputSide)
	inputOrder, outputOrder := input.Cmp(minInput), output.Cmp(maxOutput)
	if inputOrder < 0 || outputOrder > 0 {
		return errV3StepAmount
	}
	if outputOrder < 0 {
		// ExactOut caps output at the requested amount after rounding price.
		if inputOrder != 0 || output.Sign() == 0 {
			return errV3StepAmount
		}
		if next := v3NextStepPrice(start, liquidity, output, 1-inputSide, false); next == nil || next.Cmp(end) != 0 {
			return errV3StepAmount
		}
	} else if inputOrder > 0 {
		// ExactIn can spend its remaining input as fee if rounding the price
		// leaves some of the budget unused by the principal amount.
		afterFee := new(big.Int).Mul(input, big.NewInt(int64(1_000_000-feePips)))
		afterFee.Quo(afterFee, big.NewInt(1_000_000))
		if next := v3NextStepPrice(start, liquidity, afterFee, inputSide, true); next == nil || next.Cmp(end) != 0 {
			return errV3StepAmount
		}
	}
	return nil
}

func v3CeilQuotient(numerator, denominator *big.Int) *big.Int {
	var remainder big.Int
	quotient, _ := new(big.Int).QuoRem(numerator, denominator, &remainder)
	if remainder.Sign() != 0 {
		quotient.Add(quotient, big.NewInt(1))
	}
	return quotient
}

func v3NextStepPrice(price, liquidity, amount *big.Int, side int, add bool) *big.Int {
	if amount.Sign() == 0 {
		return price
	}
	if side == 1 {
		scaled := new(big.Int).Lsh(amount, 96)
		if add {
			return scaled.Quo(scaled, liquidity).Add(scaled, price)
		}
		return scaled.Sub(price, v3CeilQuotient(scaled, liquidity))
	}
	reserve := new(big.Int).Lsh(liquidity, 96)
	product := new(big.Int).Mul(amount, price)
	denominator := new(big.Int)
	if add {
		denominator.Add(reserve, product)
		if denominator.BitLen() > 256 {
			// SqrtPriceMath avoids overflowing the uint256 product and sum.
			denominator.Quo(reserve, price).Add(denominator, amount)
			return v3CeilQuotient(reserve, denominator)
		}
	} else {
		denominator.Sub(reserve, product)
		if denominator.Sign() <= 0 {
			return nil
		}
	}
	return v3CeilQuotient(reserve.Mul(reserve, price), denominator)
}
