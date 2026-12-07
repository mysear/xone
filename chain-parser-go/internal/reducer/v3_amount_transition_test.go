package reducer

import (
	"encoding/json"
	"math/big"
	"os"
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
		return validateSwapCrossings(parent, domain.Snapshot{}, []domain.FactBlock{{Swaps: []domain.SwapFact{fact}}})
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

func TestV3PositionAmountsWithoutSwap(t *testing.T) {
	parent := domain.Snapshot{Pools: []domain.Pool{{
		PoolID: "pool", Protocol: "uniswap-v3", TokenBehavior: "standard", FeeNumerator: 3000, FeeDenominator: 1_000_000,
		V3: &domain.V3State{Tick: 0, TickSpacing: 60, Liquidity: "2000000000", SqrtPriceX96: "79228162514264337593543950336"},
	}}}
	for _, tc := range []struct {
		name, kind                  string
		lower, upper                int32
		liquidity, amount0, amount1 domain.Amount
	}{
		{"mint in range", "MINT", -120, 120, "2000000000", "11963476", "11963476"},
		{"burn in range", "BURN", -120, 120, "2000000000", "11963475", "11963475"},
		{"mint below range", "MINT", 60, 120, "1", "1", "0"},
		{"mint at upper tick", "MINT", -60, 0, "1", "0", "1"},
		{"zero burn", "BURN", -120, 120, "0", "0", "0"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			blocks := []domain.FactBlock{{Liquidity: []domain.LiquidityFact{{
				PoolID: "pool", Kind: tc.kind, Amount0: tc.amount0, Amount1: tc.amount1,
				Concentrated: &domain.ConcentratedLiquidityChange{
					TickLower: tc.lower, TickUpper: tc.upper, Liquidity: tc.liquidity,
				},
			}}}}
			if err := validateSwapCrossings(parent, domain.Snapshot{}, blocks); err != nil {
				t.Fatal(err)
			}
			wrong := tc.amount1.Big()
			wrong.Add(wrong, big.NewInt(1))
			blocks[0].Liquidity[0].Amount1 = domain.Amount(wrong.String())
			if err := validateSwapCrossings(parent, domain.Snapshot{}, blocks); err != errV3PositionAmount {
				t.Fatalf("wrong position amount: %v", err)
			}
		})
	}
}

func TestV3CoveredCrossingReplaysUniswapSDKAmounts(t *testing.T) {
	raw, err := os.ReadFile("../../../dex-router/test/contracts/v3-quotes.json")
	if err != nil {
		t.Fatal(err)
	}
	var bank struct {
		Cases []struct {
			Name       string      `json:"name"`
			Pool       domain.Pool `json:"pool"`
			ZeroForOne bool        `json:"zero_for_one"`
			Expected   struct {
				domain.ConcentratedSwapState
				Consumed domain.Amount `json:"consumed_in"`
				Output   domain.Amount `json:"amount_out"`
			} `json:"expected"`
		} `json:"cases"`
	}
	if err := json.Unmarshal(raw, &bank); err != nil {
		t.Fatal(err)
	}
	wanted := map[string]bool{
		"case-0-true-1":         true, // Cross at the current price, then pay only fee.
		"case-0-true-20000000":  true,
		"case-0-false-30000000": true,
		"case-2-false-10000000": true,
		"case-5-true-1000000":   true, // Cross a range with zero active liquidity.
		"case-5-false-10000000": true,
	}
	for _, vector := range bank.Cases {
		if !wanted[vector.Name] {
			continue
		}
		delete(wanted, vector.Name)
		t.Run(vector.Name, func(t *testing.T) {
			parent := domain.Snapshot{Pools: []domain.Pool{vector.Pool}}
			swap := domain.SwapFact{PoolID: vector.Pool.PoolID, Concentrated: &vector.Expected.ConcentratedSwapState,
				Amount0In: "0", Amount1In: vector.Expected.Consumed, Amount0Out: vector.Expected.Output, Amount1Out: "0"}
			if vector.ZeroForOne {
				swap.Amount0In, swap.Amount1In, swap.Amount0Out, swap.Amount1Out = vector.Expected.Consumed, "0", "0", vector.Expected.Output
			}
			verify := func() error {
				return validateSwapCrossings(parent, domain.Snapshot{}, []domain.FactBlock{{Swaps: []domain.SwapFact{swap}}})
			}
			if err := verify(); err != nil {
				t.Fatal(err)
			}
			wrong := vector.Expected.Output.Big()
			wrong.Add(wrong, big.NewInt(1))
			if vector.ZeroForOne {
				swap.Amount1Out = domain.Amount(wrong.String())
			} else {
				swap.Amount0Out = domain.Amount(wrong.String())
			}
			if err := verify(); err != errV3StepAmount {
				t.Fatalf("wrong output accepted at the same post-state: %v", err)
			}
		})
	}
	if len(wanted) != 0 {
		t.Fatalf("missing SDK vectors: %v", wanted)
	}
}

func TestV3NewPoolReplaysFirstSwapFromEmptyBitmap(t *testing.T) {
	end := &domain.ConcentratedSwapState{Tick: -158, SqrtPriceX96: "78606812584852057823864134119", Liquidity: "1000000000"}
	child := domain.Snapshot{Pools: []domain.Pool{{
		PoolID: "pool", Protocol: "uniswap-v3", TokenBehavior: "standard", FeeNumerator: 3000, FeeDenominator: 1_000_000,
		V3: &domain.V3State{Tick: end.Tick, TickSpacing: 60, SqrtPriceX96: end.SqrtPriceX96, Liquidity: end.Liquidity},
	}}}
	initialize := domain.LiquidityFact{PoolID: "pool", Kind: "INITIALIZE",
		Initialization: &domain.ConcentratedSwapState{Tick: 0, SqrtPriceX96: "79228162514264337593543950336", Liquidity: "0"}}
	mint := func(index uint64, bound int32, liquidity, amount domain.Amount) domain.LiquidityFact {
		return domain.LiquidityFact{PoolID: "pool", Kind: "MINT", LogIndex: index, Amount0: amount, Amount1: amount,
			Concentrated: &domain.ConcentratedLiquidityChange{TickLower: -bound, TickUpper: bound, Liquidity: liquidity}}
	}
	// The first swap is case-0-true-20000000 in v3-quotes.json. The
	// child contributes only metadata. The two Mint logs provide its ticks.
	blocks := []domain.FactBlock{{
		Liquidity: []domain.LiquidityFact{initialize, mint(1, 600, "1000000000", "29553011"), mint(2, 120, "2000000000", "11963476")},
		Swaps: []domain.SwapFact{{PoolID: "pool", LogIndex: 3, Concentrated: end,
			Amount0In: "20000000", Amount1In: "0", Amount0Out: "0", Amount1Out: "19806013"}},
	}}
	verify := func() error { return validateLiquidityTransition(domain.Snapshot{}, child, blocks, "") }
	if err := verify(); err != nil {
		t.Fatal(err)
	}
	blocks[0].Liquidity[1].Amount0 = "29553010"
	if err := verify(); err != errV3PositionAmount {
		t.Fatalf("wrong first mint: %v", err)
	}
	blocks[0].Liquidity[1].Amount0 = "29553011"
	blocks[0].Swaps[0].Amount1Out = "19806014"
	if err := verify(); err != errV3StepAmount {
		t.Fatalf("wrong first swap: %v", err)
	}
	blocks[0].Swaps[0].Amount1Out = "19806013"
	end.Liquidity = "1000000001"
	if err := verify(); err == nil || err.Error() != "V3_SWAP_CROSSING_LIQUIDITY_MISMATCH" {
		t.Fatalf("wrong first crossing liquidity: %v", err)
	}
}

func TestV3ReplayBitmapKeepsEmptyWordBoundariesAndZeroNetPositions(t *testing.T) {
	bitmap := newV3ReplayBitmap(&domain.V3State{TickSpacing: 1,
		TickWords: []domain.V3BitmapWord{{WordPos: -1, Bitmap: "0"}, {WordPos: 0, Bitmap: "0"}},
	})
	assertBoundary := func(start int32, zeroForOne bool, expected int32, live bool) {
		t.Helper()
		if tick, initialized, covered := bitmap.nextBoundary(start, zeroForOne); !covered || tick != expected || initialized != live {
			t.Fatalf("boundary: %d initialized=%t covered=%t", tick, initialized, covered)
		}
	}
	assertBoundary(-1, true, -256, false)
	assertBoundary(-1, false, 255, false)
	for _, upper := range []bool{false, true} {
		if err := bitmap.applyPosition(4, big.NewInt(10), upper); err != nil {
			t.Fatal(err)
		}
	}
	assertBoundary(-1, false, 4, true)
	active := big.NewInt(5)
	position, err := bitmap.position(4)
	if err != nil {
		t.Fatal(err)
	}
	position.Cross(active, false)
	if active.Int64() != 5 {
		t.Fatal("net-zero position changed active liquidity")
	}
	for _, upper := range []bool{false, true} {
		if err := bitmap.applyPosition(4, big.NewInt(-10), upper); err != nil {
			t.Fatal(err)
		}
	}
	assertBoundary(-1, false, 255, false)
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
