package evm

import (
	"slices"
	"testing"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

func TestNativeV3ParentChecksQuietPoolsAndUntouchedTicks(t *testing.T) {
	chain := config.Chain{Key: "evm:1", BlockIntegrity: ChainNativeCommitmentsV2, UniswapV3Journal: true}
	parent := domain.Pool{ChainKey: chain.Key, PoolID: "pool", Protocol: "uniswap-v3", V3: &domain.V3State{
		TickSpacing: 60, SqrtPriceX96: "79228162514264337593543950336", Liquidity: "10",
		TickWords: []domain.V3BitmapWord{{WordPos: -1}, {WordPos: 0}},
		Ticks: []domain.V3Tick{{Tick: -60, LiquidityGross: "10", LiquidityNet: "10"},
			{Tick: 60, LiquidityGross: "10", LiquidityNet: "-10"}},
	}}
	blocks := []domain.FactBlock{{Swaps: []domain.SwapFact{{PoolID: "another-pool"}}}}
	for _, tc := range []struct {
		name, want string
		mutate     func(*domain.V3State)
	}{
		{"unchanged", "", func(*domain.V3State) {}},
		{"price", "V3_PARENT_PRICE_MISMATCH", func(core *domain.V3State) { core.SqrtPriceX96 = "79228162514264337593543950337" }},
		{"active", "V3_PARENT_LIQUIDITY_MISMATCH", func(core *domain.V3State) { core.Liquidity = "11" }},
		{"changed tick", "V3_PARENT_TICK_LIQUIDITY_MISMATCH", func(core *domain.V3State) { core.Ticks[1].LiquidityGross = "11" }},
		{"missing tick", "V3_PARENT_TICK_LIQUIDITY_MISMATCH", func(core *domain.V3State) { core.Ticks = core.Ticks[:1] }},
		{"invented tick", "V3_PARENT_TICK_LIQUIDITY_MISMATCH", func(core *domain.V3State) {
			core.Ticks = append(core.Ticks, domain.V3Tick{Tick: 120, LiquidityGross: "1", LiquidityNet: "1"})
		}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			state := *parent.V3
			state.Ticks = slices.Clone(state.Ticks)
			tc.mutate(&state)
			child := parent
			child.V3 = &state
			err := VerifyNativePoolTransitions(chain, []domain.Pool{parent}, []domain.Pool{child}, blocks)
			if tc.want == "" && err != nil || tc.want != "" && (err == nil || err.Error() != tc.want) {
				t.Fatalf("want %q, got %v", tc.want, err)
			}
			legacy := chain
			legacy.BlockIntegrity = ""
			if err := VerifyNativePoolTransitions(legacy, []domain.Pool{parent}, []domain.Pool{child}, blocks); err != nil {
				t.Fatalf("no complete receipt evidence: %v", err)
			}
		})
	}
}

func TestNativeV3ParentReconcilesWindowWithSwapAndPositionChanges(t *testing.T) {
	chain := config.Chain{Key: "evm:43114", BlockIntegrity: ChainNativeCommitmentsV2}
	parent := domain.Pool{ChainKey: chain.Key, PoolID: "pool", Protocol: "uniswap-v3", V3: &domain.V3State{
		TickSpacing: 60, SqrtPriceX96: "79228162514264337593543950336", Liquidity: "10",
		TickWords: []domain.V3BitmapWord{{WordPos: -1}, {WordPos: 0}},
		Ticks: []domain.V3Tick{{Tick: -60, LiquidityGross: "10", LiquidityNet: "10"},
			{Tick: 60, LiquidityGross: "10", LiquidityNet: "-10"}},
	}}
	end := &domain.ConcentratedSwapState{Tick: 19, SqrtPriceX96: "79305533762426314552361877504", Liquidity: "15"}
	child := parent
	child.V3 = &domain.V3State{
		TickSpacing: 60, SqrtPriceX96: end.SqrtPriceX96, Tick: end.Tick, Liquidity: "12",
		TickWords: []domain.V3BitmapWord{{WordPos: 0}, {WordPos: 1}},
		Ticks: []domain.V3Tick{{Tick: 60, LiquidityGross: "12", LiquidityNet: "-12"},
			{Tick: 15360, LiquidityGross: "1", LiquidityNet: "1"}},
	}
	blocks := []domain.FactBlock{{
		Liquidity: []domain.LiquidityFact{{PoolID: parent.PoolID, Kind: "MINT", LogIndex: 1,
			Concentrated: &domain.ConcentratedLiquidityChange{TickLower: -60, TickUpper: 60, Liquidity: "5"}}},
		Swaps: []domain.SwapFact{{PoolID: parent.PoolID, LogIndex: 2, Concentrated: end}},
	}, {
		Liquidity: []domain.LiquidityFact{{PoolID: parent.PoolID, Kind: "BURN",
			Concentrated: &domain.ConcentratedLiquidityChange{TickLower: -60, TickUpper: 60, Liquidity: "3"}}},
	}}
	verify := func() error {
		return VerifyNativePoolTransitions(chain, []domain.Pool{parent}, []domain.Pool{child}, blocks)
	}
	if err := verify(); err != nil {
		t.Fatal(err)
	}
	child.V3.Ticks[0].LiquidityGross = "13"
	if err := verify(); err == nil || err.Error() != "V3_PARENT_TICK_LIQUIDITY_MISMATCH" {
		t.Fatalf("position transition: %v", err)
	}
	child.V3.Ticks[0].LiquidityGross = "12"
	blocks[0].Swaps[0].Concentrated = nil
	if err := verify(); err == nil || err.Error() != "V3_NATIVE_SWAP_STATE_REQUIRED" {
		t.Fatalf("missing swap state: %v", err)
	}
}
