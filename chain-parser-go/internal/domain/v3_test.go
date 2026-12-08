package domain

import (
	"encoding/hex"
	"encoding/json"
	"os"
	"reflect"
	"strings"
	"testing"
)

func TestV3OracleWireKeepsSignedLimitsAndTickOrder(t *testing.T) {
	p := v3TestPool()
	p.V3.TickWords[1].Bitmap = "1"
	p.V3.Ticks = []V3Tick{{Tick: 0, LiquidityGross: "100", LiquidityNet: "100"}}
	p.V3.Oracle = &V3OracleState{
		BankUnixTimestamp: (1 << 32) + 5, ObservationIndex: 2, ObservationCardinality: 3, ObservationCardinalityNext: 4,
		LatestObservation: V3OracleObservation{BlockTimestamp: ^uint32(0), TickCumulative: "-36028797018963968", SecondsPerLiquidityCumulativeX128: "12"},
		Ticks:             []V3TickOracle{{Tick: 0, TickCumulativeOutside: "36028797018963967", SecondsPerLiquidityOutsideX128: "15", SecondsOutside: ^uint32(0)}},
	}
	wire, err := V3ToProto(p.V3)
	if err != nil {
		t.Fatal(err)
	}
	if hex.EncodeToString(wire.Oracle.LatestObservation.TickCumulative) != "80000000000000" || hex.EncodeToString(wire.Oracle.Ticks[0].TickCumulativeOutside) != "7fffffffffffff" {
		t.Fatal("oracle cumulative used a noncanonical signed width")
	}
	got, err := V3FromProto(wire)
	if err != nil || !reflect.DeepEqual(got.Oracle, p.V3.Oracle) {
		t.Fatalf("oracle state did not round trip: %v, %v", got, err)
	}
	cloned := p.Clone()
	cloned.V3.Oracle.Ticks[0].TickCumulativeOutside = "0"
	if p.V3.Oracle.Ticks[0].TickCumulativeOutside == "0" {
		t.Fatal("oracle ticks alias the original pool")
	}
	wire.Oracle.Ticks[0].Tick++
	if _, err = V3FromProto(wire); err == nil {
		t.Fatal("oracle for an uncovered tick accepted")
	}
	wire.Oracle = nil
	if got, err = V3FromProto(wire); err != nil || got.Oracle != nil {
		t.Fatal("legacy V3 wire was not preserved", err)
	}
}

func TestV3SwapFeeWireAndClone(t *testing.T) {
	p := v3TestPool()
	p.V3.TickWords[1].Bitmap = "1"
	p.V3.Ticks = []V3Tick{{Tick: 0, LiquidityGross: "100", LiquidityNet: "100"}}
	p.V3.FeeProtocol = 4 | 9<<4
	p.V3.SwapFees = &V3SwapFeeState{
		FeeGrowthGlobal0X128: "4294967296", FeeGrowthGlobal1X128: "32", ProtocolFees0: "23", ProtocolFees1: "24",
		Ticks: []V3TickFeeGrowth{{Tick: 0, FeeGrowthOutside0X128: "10", FeeGrowthOutside1X128: "99"}},
	}
	wire, err := V3ToProto(p.V3)
	if err != nil {
		t.Fatal(err)
	}
	got, err := V3FromProto(wire)
	if err != nil || !reflect.DeepEqual(got.SwapFees, p.V3.SwapFees) {
		t.Fatalf("swap fee state did not round trip: %v, %v", got, err)
	}
	cloned := p.Clone()
	cloned.V3.SwapFees.Ticks[0].FeeGrowthOutside0X128 = "11"
	if p.V3.SwapFees.Ticks[0].FeeGrowthOutside0X128 != "10" {
		t.Fatal("swap fee tick aliases the original pool")
	}
	wire.SwapFees.Ticks[0].Tick = 1
	if _, err = V3FromProto(wire); err == nil {
		t.Fatal("fee growth for an unproven tick accepted")
	}
	wire.SwapFees = nil
	if got, err = V3FromProto(wire); err != nil || got.SwapFees != nil {
		t.Fatal("reserve-only V3 wire was not preserved", err)
	}
	if err := (&PancakeLmState{Core: p.V3}).ValidateWire(); err == nil || err.Error() != "V3_SWAP_FEE_SCOPE" {
		t.Fatal("Pancake LM core accepted Uniswap fee state", err)
	}
	if err := (&SlipstreamState{Core: p.V3}).ValidateWire(); err == nil || err.Error() != "V3_SWAP_FEE_SCOPE" {
		t.Fatal("Slipstream core accepted Uniswap fee state", err)
	}
}

func TestPancakeV3SwapStateScopeAndProtocolFee(t *testing.T) {
	p := v3TestPool()
	p.ChainKey = "evm:56"
	p.Protocol = "pancake-v3"
	p.AdapterVersion = "pancake-v3/core-1"
	p.V3.Factory = PancakeBscV3Factory
	p.V3.FactoryCodeSHA256 = PancakeBscV3FactoryCodeSHA256
	p.V3.FeeProtocol = 3200 | 3400<<16
	p.V3.SwapFees = &V3SwapFeeState{
		FeeGrowthGlobal0X128: "11", FeeGrowthGlobal1X128: "12", ProtocolFees0: "3", ProtocolFees1: "4",
		Ticks: []V3TickFeeGrowth{},
	}
	if err := p.Validate(); err != nil {
		t.Fatalf("official pool rejected valid split protocol fees: %v", err)
	}
	wire, err := V3ToProto(p.V3)
	if err != nil {
		t.Fatal(err)
	}
	got, err := V3FromProto(wire)
	if err != nil || !reflect.DeepEqual(got.SwapFees, p.V3.SwapFees) || got.FeeProtocol != p.V3.FeeProtocol {
		t.Fatalf("pancake swap fee wire did not round trip: %+v, %v", got, err)
	}
	wrongDeployment := p.Clone()
	wrongDeployment.V3.FactoryCodeSHA256 = strings.Repeat("a", 64)
	if err = wrongDeployment.Validate(); err == nil || err.Error() != "V3_PANCAKE_SWAP_STATE_DEPLOYMENT" {
		t.Fatalf("unapproved deployment accepted swap state: %v", err)
	}
	p.V3.FeeProtocol = 999 | 4001<<16
	if err = p.Validate(); err == nil || err.Error() != "V3_PROTOCOL_FEE_RANGE" {
		t.Fatalf("invalid Pancake protocol fee accepted: %v", err)
	}
	p.V3.SwapFees = nil
	if err = p.Validate(); err != nil {
		t.Fatalf("legacy pure core fee range changed: %v", err)
	}
}

func v3TestPool() Pool {
	return Pool{ChainKey: "evm:31337", PoolID: "0x" + strings.Repeat("3", 40), Protocol: "uniswap-v3", Token0: "A", Token1: "B", Reserve0: "0", Reserve1: "0", FeeNumerator: 3000, FeeDenominator: 1000000, AdapterVersion: "uniswap-v3/core-1", TokenBehavior: "standard", V3: &V3State{SqrtPriceX96: "79228162514264337593543950336", Tick: 0, Liquidity: "1000000", TickSpacing: 60, Factory: "0x" + strings.Repeat("1", 40), CodeSHA256: strings.Repeat("a", 64), MaxSteps: 512, TickWords: []V3BitmapWord{{WordPos: -1, Bitmap: "0"}, {WordPos: 0, Bitmap: "0"}}, Ticks: []V3Tick{}}}
}
func TestV3ProofAndTickPriceValidation(t *testing.T) {
	p := v3TestPool()
	if e := p.Validate(); e != nil {
		t.Fatal(e)
	}
	p.V3.TickWords[1].Bitmap = "1"
	if p.Validate() == nil {
		t.Fatal("bitmap initialized tick missing")
	}
	p.V3.Ticks = []V3Tick{{Tick: 0, LiquidityGross: "100", LiquidityNet: "100"}}
	if e := p.Validate(); e != nil {
		t.Fatal(e)
	}
	p.V3.SqrtPriceX96 = "1"
	if p.Validate() == nil {
		t.Fatal("invalid price accepted")
	}
}
func TestTickMathCanonicalBoundaries(t *testing.T) {
	for tick, want := range map[int32]string{0: "79228162514264337593543950336", -887272: "4295128739", 887272: "1461446703485210103287273052203988822378723970342"} {
		got, e := SqrtRatioAtTick(tick)
		if e != nil || got.String() != want {
			t.Fatal(tick, got, e)
		}
	}
}

func TestV3SnapshotProtobufKeepsSignedLiquidityAndProof(t *testing.T) {
	raw, e := os.ReadFile("../../test/contracts/v3-state.json")
	if e != nil {
		t.Fatal(e)
	}
	var pool Pool
	if e = json.Unmarshal(raw, &pool); e != nil {
		t.Fatal(e)
	}
	base, e := os.ReadFile("../../test/fixtures/evm/baseline.json")
	if e != nil {
		t.Fatal(e)
	}
	var s Snapshot
	if e = json.Unmarshal(base, &s); e != nil {
		t.Fatal(e)
	}
	s.Pools = []Pool{pool}
	s.Reference.ScopeHash, _ = ScopeHash(s.Pools)
	wire, e := SnapshotToProto(s)
	if e != nil {
		t.Fatal(e)
	}
	got, e := SnapshotFromProto(wire)
	if e != nil {
		t.Fatal(e)
	}
	if got.Pools[0].V3 == nil || got.Pools[0].V3.Ticks[2].LiquidityNet != "-2000000000" {
		t.Fatal("V3 state lost or signed net changed")
	}
}

func TestMinimumInitializationPriceIsAValidV3State(t *testing.T) {
	raw, e := os.ReadFile("../../test/contracts/v3-minimum-state.json")
	if e != nil {
		t.Fatal(e)
	}
	var p Pool
	if e = json.Unmarshal(raw, &p); e != nil {
		t.Fatal(e)
	}
	if e = p.Validate(); e != nil {
		t.Fatal("valid initialized minimum rejected", e)
	}
}

func TestV3OptionalFactoryDigestCannotPublishUnreadableWire(t *testing.T) {
	for _, hash := range []string{"aa", "zz" + strings.Repeat("a", 62), strings.Repeat("A", 64)} {
		t.Run(hash[:2], func(t *testing.T) {
			p := v3TestPool()
			p.V3.FactoryCodeSHA256 = hash
			if p.Validate() == nil {
				t.Fatal("invalid optional factory digest accepted by domain")
			}
			if _, e := V3ToProto(p.V3); e == nil {
				t.Fatal("invalid optional factory digest published")
			}
		})
	}
	for _, hash := range []string{"", strings.Repeat("b", 64)} {
		p := v3TestPool()
		p.V3.FactoryCodeSHA256 = hash
		wire, e := V3ToProto(p.V3)
		if e != nil {
			t.Fatal(e)
		}
		got, e := V3FromProto(wire)
		if e != nil || got.FactoryCodeSHA256 != hash {
			t.Fatal("valid factory identity lost", e)
		}
	}
}
