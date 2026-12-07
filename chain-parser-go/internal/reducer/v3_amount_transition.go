package reducer

import (
	"errors"
	"math/big"

	"xone/chain-parser-go/internal/domain"
)

// When a swap stays in one compressed tick bucket, the price moves through
// at most one nonzero swap step. Check both possible request modes because a
// Swap log does not disclose amountSpecified or the caller's price limit.
func validateV3SwapStep(start, end, liquidity *big.Int, feePips uint64, swap domain.SwapFact) error {
	invalid := errors.New("V3_SWAP_STEP_AMOUNT_MISMATCH")
	inputs := [2]*big.Int{swap.Amount0In.Big(), swap.Amount1In.Big()}
	outputs := [2]*big.Int{swap.Amount0Out.Big(), swap.Amount1Out.Big()}
	for side := range inputs {
		if inputs[side] == nil || outputs[side] == nil || inputs[side].Sign() < 0 || outputs[side].Sign() < 0 {
			return invalid
		}
	}
	inputSide := 1
	if order := end.Cmp(start); order < 0 || order == 0 && inputs[0].Sign() > 0 {
		inputSide = 0
	}
	outputSide := 1 - inputSide
	if inputs[outputSide].Sign() != 0 || outputs[inputSide].Sign() != 0 {
		return invalid
	}
	input, output := inputs[inputSide], outputs[outputSide]
	if liquidity.Sign() == 0 {
		if input.Sign() == 0 && output.Sign() == 0 {
			return nil
		}
		return invalid
	}
	q96 := new(big.Int).Lsh(big.NewInt(1), 96)
	distance := new(big.Int).Abs(new(big.Int).Sub(end, start))
	scaled := new(big.Int).Mul(liquidity, distance)
	numerators := [2]*big.Int{new(big.Int).Lsh(scaled, 96), scaled}
	denominators := [2]*big.Int{new(big.Int).Mul(start, end), q96}
	netInput := v3CeilQuotient(numerators[inputSide], denominators[inputSide])
	maxOutput := new(big.Int).Quo(numerators[outputSide], denominators[outputSide])
	feeDenominator := big.NewInt(1_000_000)
	feeComplement := big.NewInt(int64(1_000_000 - feePips))
	minInput := v3CeilQuotient(new(big.Int).Mul(netInput, feeDenominator), feeComplement)
	inputOrder, outputOrder := input.Cmp(minInput), output.Cmp(maxOutput)
	if inputOrder < 0 || outputOrder > 0 {
		return invalid
	}
	if outputOrder < 0 {
		// ExactOut caps output at the requested amount after rounding price.
		if inputOrder != 0 || output.Sign() == 0 {
			return invalid
		}
		if next := v3NextStepPrice(start, liquidity, output, outputSide, false); next == nil || next.Cmp(end) != 0 {
			return invalid
		}
	} else if inputOrder > 0 {
		// ExactIn can spend its remaining input as fee if rounding the price
		// leaves some of the budget unused by the principal amount.
		afterFee := new(big.Int).Mul(input, feeComplement)
		afterFee.Quo(afterFee, feeDenominator)
		if next := v3NextStepPrice(start, liquidity, afterFee, inputSide, true); next == nil || next.Cmp(end) != 0 {
			return invalid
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
