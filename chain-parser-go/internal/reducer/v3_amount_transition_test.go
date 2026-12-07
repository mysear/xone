package reducer

import (
	"math/big"
	"testing"

	"xone/chain-parser-go/internal/domain"
)

func TestV3SameBucketSwapBindsParentPriceFeeAndAmounts(t *testing.T) {
	q96 := new(big.Int).Lsh(big.NewInt(1), 96)
	end := new(big.Int).Add(q96, new(big.Int).Rsh(q96, 10))
	if err := domain.ValidateV3PriceTick(end, 19); err != nil {
		t.Fatal(err)
	}
	parent := domain.Snapshot{Pools: []domain.Pool{{
		PoolID: "pool", Protocol: "uniswap-v3", TokenBehavior: "standard", FeeNumerator: 3000, FeeDenominator: 1_000_000,
		V3: &domain.V3State{Tick: 0, TickSpacing: 60, Liquidity: "1048576", SqrtPriceX96: domain.Amount(q96.String())},
	}}}
	swap := domain.SwapFact{PoolID: "pool", Amount0In: "0", Amount1In: "1028", Amount0Out: "1023", Amount1Out: "0",
		Concentrated: &domain.ConcentratedSwapState{Tick: 19, Liquidity: "1048576", SqrtPriceX96: domain.Amount(end.String())}}
	verify := func(fact domain.SwapFact) error {
		return validateSwapCrossings(parent, []domain.FactBlock{{Swaps: []domain.SwapFact{fact}}})
	}
	if err := verify(swap); err != nil {
		t.Fatalf("parent-priced swap: %v", err)
	}
	for _, tc := range []struct{ input, output domain.Amount }{
		{"1027", "1023"}, // Too little gross input after fees.
		{"1028", "1024"}, // Pool cannot supply this output at the observed price.
		{"1028", "1000"}, // A capped ExactOut of 1000 would stop at an earlier price.
	} {
		swap.Amount1In, swap.Amount0Out = tc.input, tc.output
		if err := verify(swap); err == nil || err.Error() != "V3_SWAP_STEP_AMOUNT_MISMATCH" {
			t.Fatalf("input %s output %s: %v", tc.input, tc.output, err)
		}
	}
}

func TestV3SwapStepAllowsExactOutCapAndExactInFeeRemainder(t *testing.T) {
	q96 := new(big.Int).Lsh(big.NewInt(1), 96)
	start := new(big.Int).Add(q96, new(big.Int).Rsh(q96, 10))
	liquidity := new(big.Int).Lsh(q96, 1)
	// Removing a single atom of token1 rounds the price down by one Q96
	// unit. The resulting geometric output is two atoms, capped to one.
	exactOut := domain.SwapFact{Amount0In: "3", Amount1In: "0", Amount0Out: "0", Amount1Out: "1"}
	end := new(big.Int).Sub(start, big.NewInt(1))
	if err := validateV3SwapStep(start, end, liquidity, 3000, exactOut); err != nil {
		t.Fatalf("capped ExactOut: %v", err)
	}
	// Two atoms in leave one after fee. That token1 input rounds to no
	// price movement, so the entire input becomes fee.
	exactIn := domain.SwapFact{Amount0In: "0", Amount1In: "2", Amount0Out: "0", Amount1Out: "0"}
	if err := validateV3SwapStep(start, start, liquidity, 3000, exactIn); err != nil {
		t.Fatalf("ExactIn fee remainder: %v", err)
	}
}
