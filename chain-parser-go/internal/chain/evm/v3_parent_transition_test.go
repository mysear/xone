package evm

import (
	"math/big"
	"slices"
	"testing"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

func TestNativeV3ParentReplaysOracleAcrossBlocksAndKnownTicks(t *testing.T) {
	const chainKey = "evm:43114"
	chain := config.Chain{Key: chainKey, BlockIntegrity: ChainNativeCommitmentsV2}
	parent := domain.Pool{ChainKey: chainKey, PoolID: "pool", Protocol: "uniswap-v3", V3: &domain.V3State{
		TickSpacing: 60, SqrtPriceX96: "79228162514264337593543950336", Liquidity: "10",
		TickWords: []domain.V3BitmapWord{{WordPos: -1}, {WordPos: 0}},
		Ticks: []domain.V3Tick{
			{Tick: -60, LiquidityGross: "10", LiquidityNet: "10"},
			{Tick: 60, LiquidityGross: "14", LiquidityNet: "-6"},
			{Tick: 120, LiquidityGross: "4", LiquidityNet: "-4"},
		},
		Oracle: &domain.V3OracleState{
			BankUnixTimestamp: 100, ObservationIndex: 1, ObservationCardinality: 2, ObservationCardinalityNext: 3,
			LatestObservation: domain.V3OracleObservation{BlockTimestamp: 99, TickCumulative: "-12", SecondsPerLiquidityCumulativeX128: "9"},
			Ticks: []domain.V3TickOracle{
				{Tick: -60, TickCumulativeOutside: "-1", SecondsPerLiquidityOutsideX128: "2", SecondsOutside: 3},
				{Tick: 60, TickCumulativeOutside: "-7", SecondsPerLiquidityOutsideX128: "20", SecondsOutside: 2},
				{Tick: 120, TickCumulativeOutside: "0", SecondsPerLiquidityOutsideX128: "0"},
			},
		},
	}}
	priceAt60, err := domain.SqrtRatioAtTick(60)
	if err != nil {
		t.Fatal(err)
	}
	end := &domain.ConcentratedSwapState{Tick: 60, SqrtPriceX96: domain.Amount(priceAt60.String()), Liquidity: "4"}
	firstLiquidity := []domain.LiquidityFact{
		{PoolID: parent.PoolID, LogIndex: 1, Kind: "MINT", Concentrated: &domain.ConcentratedLiquidityChange{TickLower: -60, TickUpper: 60, Liquidity: "5"}},
		{PoolID: parent.PoolID, LogIndex: 3, Kind: "MINT", Concentrated: &domain.ConcentratedLiquidityChange{TickLower: 60, TickUpper: 120, Liquidity: "2"}},
	}
	blocks := []domain.FactBlock{
		{Block: domain.BlockRef{TimestampMS: 110_000}, Swaps: []domain.SwapFact{{PoolID: parent.PoolID, LogIndex: 2, Concentrated: end}}, Liquidity: firstLiquidity},
		{Block: domain.BlockRef{TimestampMS: 115_000}, Liquidity: []domain.LiquidityFact{
			{PoolID: parent.PoolID, LogIndex: 0, Kind: "BURN", Concentrated: &domain.ConcentratedLiquidityChange{TickLower: 60, TickUpper: 120, Liquidity: "1"}},
		}},
	}
	child := parent.Clone()
	child.V3.Tick, child.V3.SqrtPriceX96, child.V3.Liquidity = end.Tick, end.SqrtPriceX96, "5"
	child.V3.Ticks = []domain.V3Tick{
		{Tick: -60, LiquidityGross: "15", LiquidityNet: "15"},
		{Tick: 60, LiquidityGross: "20", LiquidityNet: "-10"},
		{Tick: 120, LiquidityGross: "5", LiquidityNet: "-5"},
	}
	secondsAtFirstWrite := new(big.Int).Lsh(big.NewInt(11), 128)
	secondsAtFirstWrite.Quo(secondsAtFirstWrite, big.NewInt(10)).Add(secondsAtFirstWrite, big.NewInt(9))
	lastIncrement := new(big.Int).Lsh(big.NewInt(5), 128)
	lastIncrement.Quo(lastIncrement, big.NewInt(6))
	lastSeconds := new(big.Int).Add(secondsAtFirstWrite, lastIncrement)
	outside := new(big.Int).Sub(secondsAtFirstWrite, big.NewInt(20))
	o := child.V3.Oracle
	o.BankUnixTimestamp, o.ObservationIndex, o.ObservationCardinality = 115, 0, 3
	o.LatestObservation = domain.V3OracleObservation{
		BlockTimestamp: 115, TickCumulative: "288", SecondsPerLiquidityCumulativeX128: domain.Amount(lastSeconds.String()),
	}
	o.Ticks[1] = domain.V3TickOracle{Tick: 60, TickCumulativeOutside: "-5", SecondsPerLiquidityOutsideX128: domain.Amount(outside.String()), SecondsOutside: 108}
	for _, tc := range []struct {
		name, want string
		mutate     func(*domain.V3OracleState)
	}{
		{name: "two writes and one crossed tick"},
		{name: "wrong bank clock", want: "V3_PARENT_ORACLE_CLOCK_MISMATCH", mutate: func(state *domain.V3OracleState) { state.BankUnixTimestamp++ }},
		{name: "incorrect cumulative observation", want: "V3_PARENT_ORACLE_HEAD_MISMATCH", mutate: func(state *domain.V3OracleState) { state.LatestObservation.TickCumulative = "289" }},
		{name: "duplicate same-block write", want: "V3_PARENT_ORACLE_HEAD_MISMATCH", mutate: func(state *domain.V3OracleState) { state.ObservationIndex++ }},
		{name: "wrong crossed tick", want: "V3_PARENT_ORACLE_TICK_MISMATCH", mutate: func(state *domain.V3OracleState) { state.Ticks[1].SecondsOutside++ }},
		{name: "changed uncrossed tick", want: "V3_PARENT_ORACLE_TICK_MISMATCH", mutate: func(state *domain.V3OracleState) { state.Ticks[2].SecondsOutside++ }},
	} {
		t.Run(tc.name, func(t *testing.T) {
			candidate := child.Clone()
			if tc.mutate != nil {
				tc.mutate(candidate.V3.Oracle)
			}
			err := VerifyNativePoolTransitions(chain, []domain.Pool{parent}, []domain.Pool{candidate}, blocks)
			if tc.want == "" && err != nil || tc.want != "" && (err == nil || err.Error() != tc.want) {
				t.Fatalf("want %q, got %v", tc.want, err)
			}
		})
	}
}

func TestNativeV3ParentReplaysOracleGrowthInLogOrder(t *testing.T) {
	chain := config.Chain{Key: "evm:1", BlockIntegrity: ChainNativeCommitmentsV2, UniswapV3Journal: true}
	parent := domain.Pool{ChainKey: chain.Key, PoolID: "pool", Protocol: "uniswap-v3", V3: &domain.V3State{
		TickSpacing: 60, SqrtPriceX96: "79228162514264337593543950336", Liquidity: "1",
		Oracle: &domain.V3OracleState{
			BankUnixTimestamp: 100, ObservationIndex: 1, ObservationCardinality: 2, ObservationCardinalityNext: 2,
			LatestObservation: domain.V3OracleObservation{BlockTimestamp: 100, TickCumulative: "0", SecondsPerLiquidityCumulativeX128: "0"},
		},
	}}
	priceAt1, err := domain.SqrtRatioAtTick(1)
	if err != nil {
		t.Fatal(err)
	}
	end := &domain.ConcentratedSwapState{Tick: 1, SqrtPriceX96: domain.Amount(priceAt1.String()), Liquidity: "1"}
	child := parent.Clone()
	child.V3.Tick, child.V3.SqrtPriceX96 = end.Tick, end.SqrtPriceX96
	child.V3.Oracle.BankUnixTimestamp = 101
	child.V3.Oracle.ObservationCardinalityNext = 4
	child.V3.Oracle.LatestObservation = domain.V3OracleObservation{
		BlockTimestamp: 101, TickCumulative: "0", SecondsPerLiquidityCumulativeX128: "340282366920938463463374607431768211456",
	}
	block := domain.FactBlock{
		Block: domain.BlockRef{TimestampMS: 101_000},
		Swaps: []domain.SwapFact{{PoolID: parent.PoolID, LogIndex: 1, Concentrated: end}},
		NativeV3: &domain.NativeV3ReceiptWitness{
			Pools: map[string]domain.NativeV3ReceiptScope{parent.PoolID: {Oracle: true}},
			Events: []domain.NativeV3ReceiptEvent{
				{PoolID: parent.PoolID, LogIndex: 0, Kind: "grow", OldSetting: 2, NewSetting: 4},
			},
		},
	}
	verify := func() error {
		return VerifyNativePoolTransitions(chain, []domain.Pool{parent}, []domain.Pool{child}, []domain.FactBlock{block})
	}
	child.V3.Oracle.ObservationIndex, child.V3.Oracle.ObservationCardinality = 2, 4
	if err := verify(); err != nil {
		t.Fatalf("grow before first write: %v", err)
	}
	block.NativeV3.Events[0].LogIndex = 2
	if err := verify(); err == nil || err.Error() != "V3_PARENT_ORACLE_HEAD_MISMATCH" {
		t.Fatalf("grew the ring before seeing the grow event: %v", err)
	}
	child.V3.Oracle.ObservationIndex, child.V3.Oracle.ObservationCardinality = 0, 2
	if err := verify(); err != nil {
		t.Fatalf("grow after first write: %v", err)
	}
	block.NativeV3.Events[0].OldSetting = 3
	if err := verify(); err == nil || err.Error() != "V3_PARENT_ORACLE_CARDINALITY_NEXT_MISMATCH" {
		t.Fatalf("accepted a false previous cardinality target: %v", err)
	}
	block.NativeV3 = nil
	child.V3.Oracle.ObservationIndex, child.V3.Oracle.ObservationCardinality = 2, 4
	if err := verify(); err != nil {
		t.Fatalf("retained window without grow witness should still validate latest values: %v", err)
	}
}

func TestV3OracleReplayWrapsClockAndAccumulators(t *testing.T) {
	const maxSeconds = "1461501637330902918203684832716283019655932542975"
	replay := v3OracleReplay{
		tick: 2, liquidity: big.NewInt(0),
		latest: domain.V3OracleObservation{BlockTimestamp: ^uint32(0) - 3, TickCumulative: "36028797018963967", SecondsPerLiquidityCumulativeX128: maxSeconds},
	}
	observation, err := replay.observe(3)
	seconds := new(big.Int).Lsh(big.NewInt(7), 128)
	seconds.Sub(seconds, big.NewInt(1))
	if err != nil || observation.BlockTimestamp != 3 || observation.TickCumulative != "-36028797018963955" || observation.SecondsPerLiquidityCumulativeX128 != domain.Amount(seconds.String()) {
		t.Fatalf("unexpected wrapped observation %+v, %v", observation, err)
	}
}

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

func TestNativeV3ParentChecksOracleContinuity(t *testing.T) {
	for _, profile := range []struct {
		protocol string
		chain    config.Chain
	}{
		{"uniswap-v3", config.Chain{Key: "evm:1", BlockIntegrity: ChainNativeCommitmentsV2, UniswapV3Journal: true}},
		{"pancake-v3", config.Chain{Key: "evm:56", BlockIntegrity: ChainNativeCommitmentsV2, PancakeV3Journal: true}},
	} {
		t.Run(profile.protocol, func(t *testing.T) {
			parent := domain.Pool{ChainKey: profile.chain.Key, PoolID: "pool", Protocol: profile.protocol, V3: &domain.V3State{
				TickSpacing: 60, SqrtPriceX96: "79228162514264337593543950336", Liquidity: "10",
				TickWords: []domain.V3BitmapWord{{WordPos: -1}, {WordPos: 0}},
				Ticks: []domain.V3Tick{{Tick: -60, LiquidityGross: "10", LiquidityNet: "10"},
					{Tick: 60, LiquidityGross: "10", LiquidityNet: "-10"}},
				Oracle: &domain.V3OracleState{
					BankUnixTimestamp: 100, ObservationIndex: 1, ObservationCardinality: 3, ObservationCardinalityNext: 4,
					LatestObservation: domain.V3OracleObservation{BlockTimestamp: 99, TickCumulative: "-12", SecondsPerLiquidityCumulativeX128: "9"},
					Ticks: []domain.V3TickOracle{
						{Tick: -60, TickCumulativeOutside: "-1", SecondsPerLiquidityOutsideX128: "2", SecondsOutside: 3},
						{Tick: 60, TickCumulativeOutside: "0", SecondsPerLiquidityOutsideX128: "0"},
					},
				},
			}}
			for _, tc := range []struct {
				name, want string
				mutate     func(*domain.V3OracleState)
			}{
				{name: "new block time"},
				{name: "target growth", mutate: func(o *domain.V3OracleState) { o.ObservationCardinalityNext++ }},
				{name: "target reduction", want: "V3_PARENT_ORACLE_CARDINALITY_NEXT_MISMATCH", mutate: func(o *domain.V3OracleState) { o.ObservationCardinalityNext-- }},
				{name: "changed index", want: "V3_PARENT_ORACLE_HEAD_MISMATCH", mutate: func(o *domain.V3OracleState) { o.ObservationIndex++ }},
				{name: "activated cardinality", want: "V3_PARENT_ORACLE_HEAD_MISMATCH", mutate: func(o *domain.V3OracleState) { o.ObservationCardinality++ }},
				{name: "changed head with zero liquidity deltas", want: "V3_PARENT_ORACLE_HEAD_MISMATCH", mutate: func(o *domain.V3OracleState) { o.LatestObservation.BlockTimestamp++ }},
				{name: "changed tick with zero liquidity deltas", want: "V3_PARENT_ORACLE_TICK_MISMATCH", mutate: func(o *domain.V3OracleState) { o.Ticks[0].SecondsOutside++ }},
			} {
				t.Run(tc.name, func(t *testing.T) {
					state := *parent.V3
					oracle := *state.Oracle
					oracle.Ticks = slices.Clone(oracle.Ticks)
					oracle.BankUnixTimestamp = 112
					if tc.mutate != nil {
						tc.mutate(&oracle)
					}
					state.Oracle = &oracle
					child := parent
					child.V3 = &state
					zero := &domain.ConcentratedLiquidityChange{TickLower: -60, TickUpper: 60, Liquidity: "0"}
					blocks := []domain.FactBlock{{
						Swaps: []domain.SwapFact{{PoolID: "other-pool"}},
						Liquidity: []domain.LiquidityFact{
							{PoolID: parent.PoolID, Kind: "MINT", Concentrated: zero},
							{PoolID: parent.PoolID, Kind: "BURN", Concentrated: zero},
						},
					}}
					verify := func() error {
						return VerifyNativePoolTransitions(profile.chain, []domain.Pool{parent}, []domain.Pool{child}, blocks)
					}
					err := verify()
					if tc.want == "" && err != nil || tc.want != "" && (err == nil || err.Error() != tc.want) {
						t.Fatalf("want %q, got %v", tc.want, err)
					}
					legacy := *parent.V3
					legacy.Oracle = nil
					parentWithLegacyState := parent
					parentWithLegacyState.V3 = &legacy
					if err := VerifyNativePoolTransitions(profile.chain, []domain.Pool{parentWithLegacyState}, []domain.Pool{child}, blocks); err != nil {
						t.Fatalf("legacy parent: %v", err)
					}
				})
			}
			state := *parent.V3
			oracle := *state.Oracle
			oracle.LatestObservation.BlockTimestamp++
			state.Oracle = &oracle
			child := parent
			child.V3 = &state
			legacyPosition := []domain.FactBlock{{Liquidity: []domain.LiquidityFact{{PoolID: parent.PoolID, Kind: "BURN"}}}}
			if err := VerifyNativePoolTransitions(profile.chain, []domain.Pool{parent}, []domain.Pool{child}, legacyPosition); err != nil {
				t.Fatalf("position fact without original delta: %v", err)
			}
			swapState := &domain.ConcentratedSwapState{Tick: state.Tick, SqrtPriceX96: state.SqrtPriceX96, Liquidity: state.Liquidity}
			swaps := []domain.FactBlock{{Swaps: []domain.SwapFact{{PoolID: parent.PoolID,
				Concentrated: swapState,
			}}}}
			if err := VerifyNativePoolTransitions(profile.chain, []domain.Pool{parent}, []domain.Pool{child}, swaps); err == nil || err.Error() != "V3_PARENT_ORACLE_HEAD_MISMATCH" {
				t.Fatalf("same-tick swap must retain the oracle head: %v", err)
			}
			state.Tick, swapState.Tick = 19, 19
			state.SqrtPriceX96, swapState.SqrtPriceX96 = "79305533762426314552361877504", "79305533762426314552361877504"
			if err := VerifyNativePoolTransitions(profile.chain, []domain.Pool{parent}, []domain.Pool{child}, swaps); err != nil {
				t.Fatalf("tick-changing swap may write the oracle: %v", err)
			}
			state = *parent.V3
			state.Oracle = &oracle
			state.Ticks = slices.Clone(state.Ticks)
			state.Ticks[1].LiquidityGross, state.Ticks[1].LiquidityNet = "11", "-9"
			state.Ticks = append(state.Ticks, domain.V3Tick{Tick: 120, LiquidityGross: "1", LiquidityNet: "-1"})
			oracle.Ticks = append(slices.Clone(oracle.Ticks), domain.V3TickOracle{Tick: 120, TickCumulativeOutside: "0", SecondsPerLiquidityOutsideX128: "0"})
			outOfRangeMint := []domain.FactBlock{{Liquidity: []domain.LiquidityFact{{PoolID: parent.PoolID, Kind: "MINT",
				Concentrated: &domain.ConcentratedLiquidityChange{TickLower: 60, TickUpper: 120, Liquidity: "1"},
			}}}}
			if err := VerifyNativePoolTransitions(profile.chain, []domain.Pool{parent}, []domain.Pool{child}, outOfRangeMint); err == nil || err.Error() != "V3_PARENT_ORACLE_HEAD_MISMATCH" {
				t.Fatalf("out-of-range position must retain the oracle head: %v", err)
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
