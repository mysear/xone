package evm

import (
	"context"
	"math/big"
	"strings"
	"testing"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/crypto"
	"xone/chain-parser-go/internal/domain"
)

func TestSlipstreamNativeProofPackedQuoteState(t *testing.T) {
	core := &domain.V3State{
		Tick: -257, TickSpacing: 1, SqrtPriceX96: "7", Liquidity: "8",
		Ticks: []domain.V3Tick{{Tick: -257, LiquidityGross: "7", LiquidityNet: "-5"}},
	}
	state := &domain.SlipstreamState{
		Core: core, ObservationIndex: 1, ObservationCardinality: 2, ObservationCardinalityNext: 3,
		StakedLiquidity: "2", LastUpdated: 3, MaxLiquidityPerTick: "4", GaugeFees0: "5", GaugeFees1: "6",
		FeeGrowthGlobal0: "0", FeeGrowthGlobal1: "0", RewardGrowthGlobal: "0", RewardRate: "0", RewardReserve: "0", PeriodFinish: "0", Rollover: "0",
		Ticks: []domain.SlipstreamTick{{Tick: -257, StakedLiquidityNet: "-8", FeeGrowthOutside0: "9", FeeGrowthOutside1: "10", RewardGrowthOutside: "11",
			TickCumulativeOutside: "-2", SecondsPerLiquidityOutsideX128: "5", SecondsOutside: 7, Initialized: true}},
	}
	pool := domain.Pool{SlipstreamContext: state}
	key := crypto.Keccak256Hash(common.FromHex(strings.Repeat("ff", 30)+"feff"), common.HexToHash("0x11").Bytes())
	keyAfter := func(offset int64) common.Hash {
		return common.BigToHash(new(big.Int).Add(key.Big(), big.NewInt(offset)))
	}
	expected := map[common.Hash]string{
		common.HexToHash("0x06"): "0x000001000300020001fffeff" + strings.Repeat("00", 19) + "07",
		common.HexToHash("0x10"): "0x" + strings.Repeat("00", 15) + "04" + strings.Repeat("00", 15) + "08",
		key:                      "0x" + strings.Repeat("ff", 15) + "fb" + strings.Repeat("00", 15) + "07",
		keyAfter(1):              "0x" + strings.Repeat("00", 16) + strings.Repeat("ff", 15) + "f8",
		keyAfter(5):              "0x0100000007" + strings.Repeat("00", 19) + "05fffffffffffffe",
	}
	for _, slot := range slipstreamPoolProofSlots(pool, core) {
		if want, ok := expected[slot.key]; ok {
			if !slot.matches(want) {
				t.Errorf("slot %s packed as %s, want %s", slot.key, slot.value, want)
			}
			delete(expected, slot.key)
		}
	}
	if len(expected) != 0 {
		t.Fatal("missing quote slots", expected)
	}
}

func TestSlipstreamNativeObservationDecodesPackedSignedOracle(t *testing.T) {
	const value = "0x01" + "ffffffffffffffffffffffffffffffffffffffff" + "80000000000000" + "ffffffff"
	word := common.HexToHash(value)
	got, err := decodeSlipstreamObservationSlot(word)
	want := domain.SlipstreamObservation{BlockTimestamp: 4294967295, TickCumulative: "-36028797018963968",
		SecondsPerLiquidityCumulativeX128: "1461501637330902918203684832716283019655932542975", Initialized: true}
	if err != nil || got != want {
		t.Fatalf("got %+v, want %+v: %v", got, want, err)
	}
	word[0] = 2
	if _, err = decodeSlipstreamObservationSlot(word); err == nil {
		t.Fatal("invalid initialized byte accepted")
	}
}

func TestSlipstreamBalanceViewUsesDeclaredSenderAndOrigin(t *testing.T) {
	// A view returns the sum of ORIGIN and CALLER using PUSH0 for memory offsets.
	code := common.FromHex("0x3233015f5260205ff3")
	caller := common.HexToAddress("0x2a")
	value, missing, err := executeCommittedViewFrom(context.Background(), code, common.HexToAddress("0x1234"), viewInput(), nil, nil, caller, true)
	if err != nil || missing != nil || common.BytesToHash(value) != common.HexToHash("0x54") {
		t.Fatal(value, missing, err)
	}
}
