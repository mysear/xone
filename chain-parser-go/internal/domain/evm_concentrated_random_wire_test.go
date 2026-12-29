package domain

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"math/big"
	"os"
	"reflect"
	"sort"
	"strconv"
	"strings"
	"testing"

	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/reflect/protoreflect"
	pb "xone/common/protoc/golang/dexpb"
)

// Tag references below are to common/protoc/proto/dex/v1/state.proto.
// Match dex-router/crates/domain/tests/evm_concentrated_wire.rs: storage
// order is always token0, token1. No direction-dependent swap or fee scaling.
// Generated messages appear only at the two production boundaries.
type cwWire []byte

func (w *cwWire) varint(x uint64) {
	for x >= 128 {
		*w = append(*w, byte(x)|128)
		x >>= 7
	}
	*w = append(*w, byte(x))
}
func (w *cwWire) present(tag int, x uint64) { w.varint(uint64(tag) << 3); w.varint(x) }
func (w *cwWire) opt(tag int, x uint32)     { w.present(tag, uint64(x)) }
func (w *cwWire) flag(tag int, x bool) {
	if x {
		w.present(tag, 1)
	} else {
		w.present(tag, 0)
	}
}
func (w *cwWire) u(tag int, x uint32) {
	if x != 0 {
		w.opt(tag, x)
	}
}
func (w *cwWire) wide(tag int, x uint64) {
	if x != 0 {
		w.present(tag, x)
	}
}
func cwZig(x int32) uint32              { return uint32(x<<1) ^ uint32(x>>31) }
func (w *cwWire) sint(tag int, x int32) { w.u(tag, cwZig(x)) }
func (w *cwWire) msg(tag int, b cwWire) {
	w.varint(uint64(tag)<<3 | 2)
	w.varint(uint64(len(b)))
	*w = append(*w, b...)
}
func (w *cwWire) text(tag int, s string) {
	if s != "" {
		w.msg(tag, []byte(s))
	}
}
func (w *cwWire) digest(tag int, s string) {
	if s == "" {
		return
	}
	b, err := hex.DecodeString(strings.TrimPrefix(s, "0x"))
	if err != nil {
		panic(err)
	}
	w.msg(tag, b)
}
func cwInt(s string) *big.Int {
	n, ok := new(big.Int).SetString(s, 10)
	if !ok {
		panic(s)
	}
	return n
}
func cwPow(n int) *big.Int { return new(big.Int).Lsh(big.NewInt(1), uint(n)) }
func (w *cwWire) signed(tag int, s string, n int) {
	x := cwInt(s)
	if x.Sign() < 0 {
		x.Add(x, cwPow(8*n))
	}
	w.msg(tag, x.FillBytes(make([]byte, n)))
}

// L4: even zero is a message containing exactly 32 bytes, big endian.
func (w *cwWire) amount(tag int, a Amount) {
	var child cwWire
	child.msg(1, cwInt(string(a)).FillBytes(make([]byte, 32)))
	w.msg(tag, child)
}

// All repeated fields here are messages, never packed. Pin the primitive
// separately so packed zero elements cannot be confused with absent fields.
func TestCWPrimitive(t *testing.T) {
	var packed, w cwWire
	for _, v := range []uint64{0, 127, 128, 300, 1 << 32} {
		packed.varint(v)
	}
	w.msg(16, packed)
	if hex.EncodeToString(w) != "82010b007f8001ac028080808010" || cwZig(-1<<31) != 0xffffffff || cwZig(1<<31-1) != 0xfffffffe {
		t.Fatalf("packed=%x or zigzag boundary", w)
	}
}

// L16-21: raw balances, not synchronized reserves. All three clocks
// are optional on the wire but mandatory (including explicit zero) in Go.
func cwV2(s *V2SwapState) (w cwWire) {
	w.amount(1, s.RawBalance0)
	w.amount(2, s.RawBalance1)
	w.opt(3, s.BlockTimestampLast)
	w.amount(4, s.Price0CumulativeLast)
	w.amount(5, s.Price1CumulativeLast)
	if s.Unlocked {
		w.flag(6, true)
	}
	w.digest(7, s.FactoryCodeSHA256)
	w.present(8, s.BankBlockNumber)
	w.digest(9, s.BankBlockHash)
	w.present(10, s.BankUnixTimestamp)
	return
}

// L23-24,58-63. Word and tick zero are implicit here. LM and Slipstream
// tick messages instead carry optional sint32, including encoded zero.
func (w *cwWire) window(tag int, words []V3BitmapWord, ticks []V3Tick) {
	for _, v := range words {
		var b cwWire
		b.sint(1, v.WordPos)
		b.amount(2, v.Bitmap)
		w.msg(tag, b)
	}
	for _, v := range ticks {
		var b cwWire
		b.sint(1, v.Tick)
		b.amount(2, v.LiquidityGross)
		b.signed(3, v.LiquidityNet, 16)
		w.msg(tag+1, b)
	}
}

// L25-50
func cwV3(s *V3State) (w cwWire) {
	w.amount(1, s.SqrtPriceX96)
	w.sint(2, s.Tick)
	w.amount(3, s.Liquidity)
	w.sint(4, s.TickSpacing)
	w.text(5, s.Factory)
	w.digest(6, s.CodeSHA256)
	w.u(7, s.MaxSteps)
	w.window(8, s.TickWords, s.Ticks)
	w.u(20, s.FeeProtocol)
	w.digest(21, s.FactoryCodeSHA256)
	w.text(22, s.Implementation)
	w.digest(23, s.ImplementationCodeSHA256)
	if f := s.SwapFees; f != nil {
		var a cwWire
		a.amount(1, f.FeeGrowthGlobal0X128)
		a.amount(2, f.FeeGrowthGlobal1X128)
		a.amount(3, f.ProtocolFees0)
		a.amount(4, f.ProtocolFees1)
		for _, v := range f.Ticks {
			var b cwWire
			b.sint(1, v.Tick)
			b.amount(2, v.FeeGrowthOutside0X128)
			b.amount(3, v.FeeGrowthOutside1X128)
			a.msg(5, b)
		}
		w.msg(24, a)
	}
	if o := s.Oracle; o != nil {
		var a, l cwWire
		a.wide(1, o.BankUnixTimestamp)
		a.u(2, o.ObservationIndex)
		a.u(3, o.ObservationCardinality)
		a.u(4, o.ObservationCardinalityNext)
		v := o.LatestObservation
		l.u(1, v.BlockTimestamp)
		l.signed(2, v.TickCumulative, 7)
		l.amount(3, v.SecondsPerLiquidityCumulativeX128)
		a.msg(5, l)
		for _, v := range o.Ticks {
			var b cwWire
			b.sint(1, v.Tick)
			b.signed(2, v.TickCumulativeOutside, 7)
			b.amount(3, v.SecondsPerLiquidityOutsideX128)
			b.u(4, v.SecondsOutside)
			a.msg(6, b)
		}
		w.msg(25, a)
	}
	return
}

// L58-69,384. Observed LP fee (millionths) differs from immutable
// key_fee for a dynamic key. Parameters are absent for Uniswap V4.
func cwCL(s *SingletonCLState) (w cwWire) {
	w.text(1, s.Manager)
	w.digest(2, s.ManagerCodeSHA256)
	w.digest(3, s.PoolID)
	w.u(4, s.LPFee)
	w.u(5, s.ProtocolFee0)
	w.u(6, s.ProtocolFee1)
	w.text(7, s.Hooks)
	w.digest(8, s.Parameters)
	var b cwWire
	c := s.Core
	b.amount(1, c.SqrtPriceX96)
	b.sint(2, c.Tick)
	b.amount(3, c.Liquidity)
	b.sint(4, c.TickSpacing)
	b.u(5, c.MaxSteps)
	b.window(6, c.TickWords, c.Ticks)
	w.msg(9, b)
	return
}
func cwAdvanced(s *SingletonAdvancedState) (w cwWire) {
	w.text(1, s.Protocol)
	w.text(2, s.Currency0)
	w.text(3, s.Currency1)
	w.u(4, s.KeyFee)
	w.digest(5, s.SnapshotBlockHash)
	w.msg(6, cwCL(&s.Snapshot))
	w.text(7, s.HookModel)
	return
}

// L479-498,587-610. LFJ raw reserves include protocol fees. Infinity
// keeps application reserves and protocol fees in separate fields.
func cwBin(id uint32, a, b, shares Amount) (w cwWire) {
	w.u(1, id)
	w.amount(2, a)
	w.amount(3, b)
	w.amount(4, shares)
	return
}
func cwInfinity(s *InfinityBinState) (w cwWire) {
	w.text(1, s.Manager)
	w.digest(2, s.ManagerCodeSHA256)
	w.text(3, s.Vault)
	w.digest(4, s.VaultCodeSHA256)
	w.digest(5, s.PoolID)
	w.text(6, s.Hooks)
	w.digest(7, s.Parameters)
	w.digest(8, s.Token0CodeSHA256)
	w.digest(9, s.Token1CodeSHA256)
	w.u(10, s.BinStep)
	w.u(11, s.ActiveID)
	w.u(12, s.LPFee)
	w.u(13, s.ProtocolFee0)
	w.u(14, s.ProtocolFee1)
	w.u(15, s.MaxBins)
	w.u(16, s.MaxTreeWords)
	w.u(17, s.MaxSteps)
	w.amount(18, s.TreeLevel0)
	for level, words := range [][]InfinityBinTreeWord{s.TreeLevel1, s.TreeLevel2} {
		for _, v := range words {
			var b cwWire
			b.u(1, v.Index)
			b.amount(2, v.Value)
			w.msg(19+level, b)
		}
	}
	for _, v := range s.Bins {
		w.msg(21, cwBin(v.ID, v.Reserve0, v.Reserve1, v.TotalShares))
	}
	w.amount(22, s.AppReserve0)
	w.amount(23, s.AppReserve1)
	w.amount(24, s.ProtocolFees0)
	w.amount(25, s.ProtocolFees1)
	w.wide(26, s.BlockNumber)
	w.wide(27, s.Timestamp)
	w.digest(28, s.BlockHash)
	if v := s.DetachedActive; v != nil {
		w.msg(29, cwBin(v.ID, v.Reserve0, v.Reserve1, v.TotalShares))
	}
	w.text(30, s.HookModel)
	return
}
func cwLFJ(s *LfjState) (w cwWire) {
	w.digest(1, s.CodeSHA256)
	w.text(2, s.Implementation)
	w.digest(3, s.ImplementationCodeSHA256)
	w.text(4, s.Factory)
	w.digest(5, s.FactoryCodeSHA256)
	w.digest(6, s.Token0CodeSHA256)
	w.digest(7, s.Token1CodeSHA256)
	w.digest(8, s.BlockHash)
	w.present(9, s.BlockNumber)
	w.present(10, s.Timestamp)
	w.u(11, s.BinStep)
	w.amount(12, s.Parameters)
	w.amount(13, s.RawReserve0)
	w.amount(14, s.RawReserve1)
	w.amount(15, s.ProtocolFees0)
	w.amount(16, s.ProtocolFees1)
	for _, v := range s.Bins {
		w.msg(17, cwBin(v.ID, v.Reserve0, v.Reserve1, v.TotalShares))
	}
	for _, v := range s.OracleSamples {
		var b cwWire
		b.u(1, v.Index)
		b.amount(2, v.Data)
		w.msg(18, b)
	}
	w.u(19, s.MaxBins)
	w.u(20, s.MaxSteps)
	return
}

// L612-655
func cwDynamic(s *SlipstreamDynamicFee) (w cwWire) {
	w.opt(1, s.BaseFee)
	w.opt(2, s.FeeCap)
	w.present(3, s.ScalingFactor)
	w.flag(4, s.InitialFeeEnabled)
	w.opt(5, s.InitialFee)
	w.present(6, s.DefaultScalingFactor)
	w.opt(7, s.DefaultFeeCap)
	w.opt(8, s.SecondsAgo)
	return
}
func cwModule(s *SlipstreamModule) (w cwWire) {
	w.text(1, s.Kind)
	w.text(2, s.Address)
	w.digest(3, s.CodeSHA256)
	w.digest(4, s.TemplateSHA256)
	w.text(5, s.Factory)
	w.opt(6, s.CustomFee)
	if s.Dynamic != nil {
		w.msg(7, cwDynamic(s.Dynamic))
	}
	return
}
func cwOrigin(s *SlipstreamOrigin) (w cwWire) {
	w.text(1, s.Origin)
	w.opt(2, s.Discount)
	w.opt(3, s.ViewSwapFee)
	w.opt(4, s.ViewUnstakedFee)
	return
}
func cwSlipTick(s *SlipstreamTick) (w cwWire) {
	w.opt(1, cwZig(s.Tick))
	w.amount(2, s.LiquidityGross)
	w.signed(3, s.LiquidityNet, 16)
	w.signed(4, s.StakedLiquidityNet, 16)
	w.amount(5, s.FeeGrowthOutside0)
	w.amount(6, s.FeeGrowthOutside1)
	w.amount(7, s.RewardGrowthOutside)
	w.signed(8, s.TickCumulativeOutside, 7)
	w.amount(9, s.SecondsPerLiquidityOutsideX128)
	w.opt(10, s.SecondsOutside)
	w.flag(11, s.Initialized)
	return
}
func cwSlipObs(s *SlipstreamObservation) (w cwWire) {
	w.opt(1, s.BlockTimestamp)
	w.signed(2, s.TickCumulative, 7)
	w.amount(3, s.SecondsPerLiquidityCumulativeX128)
	w.flag(4, s.Initialized)
	return
}
func cwSlip(s *SlipstreamState) (w cwWire) {
	w.msg(1, cwV3(s.Core))
	w.digest(2, s.ImplementationTemplateSHA256)
	w.digest(3, s.FactoryTemplateSHA256)
	w.digest(4, s.Token0CodeSHA256)
	w.digest(5, s.Token1CodeSHA256)
	w.text(6, s.FactoryVoter)
	w.digest(7, s.VoterCodeSHA256)
	w.text(8, s.VoterGauge)
	w.flag(9, s.VoterGaugeAlive)
	w.opt(10, s.FactoryDefaultFee)
	w.opt(11, s.FactoryDefaultUnstakedFee)
	w.flag(12, s.FactoryRegistered)
	w.msg(13, cwModule(&s.SwapFeeModule))
	w.msg(14, cwModule(&s.UnstakedFeeModule))
	for i := range s.Origins {
		w.msg(15, cwOrigin(&s.Origins[i]))
	}
	w.text(16, s.ViewOrigin)
	w.opt(17, s.ViewSwapFee)
	w.opt(18, s.ViewUnstakedFee)
	w.amount(19, s.RawBalance0)
	w.amount(20, s.RawBalance1)
	w.amount(21, s.FeeGrowthGlobal0)
	w.amount(22, s.FeeGrowthGlobal1)
	w.amount(23, s.RewardGrowthGlobal)
	w.amount(24, s.GaugeFees0)
	w.amount(25, s.GaugeFees1)
	w.amount(26, s.RewardRate)
	w.amount(27, s.RewardReserve)
	w.amount(28, s.PeriodFinish)
	w.amount(29, s.Rollover)
	w.amount(30, s.StakedLiquidity)
	w.opt(31, s.LastUpdated)
	w.amount(32, s.MaxLiquidityPerTick)
	w.text(33, s.Gauge)
	w.text(34, s.NFT)
	w.text(35, s.FactoryRegistry)
	w.opt(36, s.ObservationIndex)
	w.opt(37, s.ObservationCardinality)
	w.opt(38, s.ObservationCardinalityNext)
	w.flag(39, s.Unlocked)
	for i := range s.Ticks {
		w.msg(40, cwSlipTick(&s.Ticks[i]))
	}
	for i := range s.Observations {
		w.msg(41, cwSlipObs(&s.Observations[i]))
	}
	w.digest(42, s.BlockHash)
	w.present(43, s.BlockNumber)
	w.present(44, s.Timestamp)
	w.opt(45, s.MaxObservations)
	w.flag(46, s.Derived)
	return
}
func cwLMTick(s *PancakeLmTick) (w cwWire) {
	w.opt(1, cwZig(s.Tick))
	w.amount(2, s.LiquidityGross)
	w.signed(3, s.LiquidityNet, 16)
	w.amount(4, s.RewardGrowthOutside)
	return
}
func cwLedgerTick(s *PancakeLedgerTick) (w cwWire) {
	w.opt(1, cwZig(s.Tick))
	w.amount(2, s.LiquidityGross)
	w.signed(3, s.LiquidityNet, 16)
	w.amount(4, s.FeeGrowthOutside0)
	w.amount(5, s.FeeGrowthOutside1)
	w.signed(6, s.TickCumulativeOutside, 7)
	w.amount(7, s.SecondsPerLiquidityOutsideX128)
	w.opt(8, s.SecondsOutside)
	w.flag(9, s.Initialized)
	return
}
func cwObservation(s *PancakeObservation) (w cwWire) {
	w.opt(1, s.BlockTimestamp)
	w.signed(2, s.TickCumulative, 7)
	w.amount(3, s.SecondsPerLiquidityCumulativeX128)
	w.flag(4, s.Initialized)
	return
}
func cwChef(s *PancakeMasterChef) (w cwWire) {
	w.text(1, s.Address)
	w.digest(2, s.CodeSHA256)
	w.digest(3, s.TemplateSHA256)
	w.text(4, s.Cake)
	w.text(5, s.Weth)
	w.text(6, s.PositionManager)
	w.amount(7, s.PoolPid)
	w.text(8, s.PoolAddress)
	w.text(9, s.PoolToken0)
	w.text(10, s.PoolToken1)
	w.opt(11, s.PoolFee)
	w.amount(12, s.PoolAllocPoint)
	w.amount(13, s.TotalAllocPoint)
	w.amount(14, s.LatestPeriodCakePerSecond)
	w.amount(15, s.LatestPeriodEndTime)
	w.amount(16, s.ViewRewardPerSecond)
	w.amount(17, s.ViewEndTime)
	return
}
func cwLM(s *PancakeLm) (w cwWire) {
	w.text(1, s.Address)
	w.digest(2, s.CodeSHA256)
	w.digest(3, s.TemplateSHA256)
	w.text(4, s.Pool)
	w.text(5, s.MasterChef)
	w.amount(6, s.RewardGrowthGlobal)
	w.amount(7, s.Liquidity)
	w.opt(8, s.LastRewardTimestamp)
	for i := range s.Ticks {
		w.msg(9, cwLMTick(&s.Ticks[i]))
	}
	return
}
func cwLedger(s *PancakeLmState) (w cwWire) {
	w.msg(1, cwV3(s.Core))
	w.opt(2, cwZig(s.Tick))
	w.opt(3, s.FeeProtocol)
	w.digest(4, s.PoolTemplateSHA256)
	w.digest(5, s.FactoryTemplateSHA256)
	w.digest(6, s.Token0CodeSHA256)
	w.digest(7, s.Token1CodeSHA256)
	w.flag(8, s.FactoryRegistered)
	w.msg(9, cwChef(&s.MasterChef))
	w.msg(10, cwLM(&s.Lm))
	w.amount(11, s.RawBalance0)
	w.amount(12, s.RawBalance1)
	w.amount(13, s.FeeGrowthGlobal0)
	w.amount(14, s.FeeGrowthGlobal1)
	w.amount(15, s.ProtocolFees0)
	w.amount(16, s.ProtocolFees1)
	w.amount(17, s.MaxLiquidityPerTick)
	w.opt(18, s.ObservationIndex)
	w.opt(19, s.ObservationCardinality)
	w.opt(20, s.ObservationCardinalityNext)
	w.flag(21, s.Unlocked)
	for i := range s.Ticks {
		w.msg(22, cwLedgerTick(&s.Ticks[i]))
	}
	for i := range s.Observations {
		w.msg(23, cwObservation(&s.Observations[i]))
	}
	w.digest(24, s.BlockHash)
	w.present(25, s.BlockNumber)
	w.present(26, s.Timestamp)
	w.opt(27, s.MaxObservations)
	w.flag(28, s.Derived)
	return
}
func (w *cwWire) flags(tag int, fs []PancakeBscLmFlag) {
	for _, f := range fs {
		var b cwWire
		b.opt(1, cwZig(f.Tick))
		b.flag(2, f.Migrated)
		w.msg(tag, b)
	}
}
func cwBSC(s *PancakeBscLmState) (w cwWire) {
	w.msg(1, cwLedger(&s.Ledger))
	w.flag(2, s.Initialization)
	w.flags(3, s.Flags)
	for _, p := range s.Predecessors {
		var b cwWire
		b.text(1, p.Address)
		b.digest(2, p.CodeSHA256)
		b.digest(3, p.TemplateSHA256)
		for i := range p.Ticks {
			b.msg(4, cwLMTick(&p.Ticks[i]))
		}
		b.flags(5, p.Flags)
		w.msg(4, b)
	}
	return
}

func cwMarshal(t *testing.T, m proto.Message) []byte {
	t.Helper()
	b, e := (&proto.MarshalOptions{Deterministic: true}).Marshal(m)
	if e != nil {
		t.Fatal(e)
	}
	return b
}
func cwLoadJSON(t *testing.T, file string, dst any) {
	t.Helper()
	b, e := os.ReadFile("../../test/contracts/" + file)
	if e != nil {
		t.Fatal(e)
	}
	if e = json.Unmarshal(b, dst); e != nil {
		t.Fatal(e)
	}
}

func cwHex(seed int, salt string) string {
	h := sha256.Sum256([]byte(strconv.Itoa(seed) + ":" + salt))
	return hex.EncodeToString(h[:])
}
func cwAddress(seed int, salt string) string { return "0x" + cwHex(seed, salt)[24:] }
func cwAmount(seed int, salt string) Amount {
	h := sha256.Sum256([]byte(strconv.Itoa(seed) + ":" + salt))
	return Amount(new(big.Int).SetBytes(h[:]).String())
}
func cwCheck(t *testing.T, n string, i int, manual []byte, actual proto.Message, decode func([]byte) (any, error), want any) {
	t.Helper()
	if got := cwMarshal(t, actual); !bytes.Equal(got, manual) {
		t.Fatalf("%s %d bytes differ go=%x manual=%x", n, i, got, manual)
	}
	decoded, e := decode(manual)
	if e != nil {
		t.Fatalf("%s %d decode: %v", n, i, e)
	}
	if !reflect.DeepEqual(decoded, want) {
		t.Fatalf("%s %d roundtrip mismatch\nwant=%#v\ngot=%#v", n, i, want, decoded)
	}
}

func TestCWRandomIndependentStates(t *testing.T) {
	t.Run("v2", func(t *testing.T) {
		var f struct{ Cases []struct{ Snapshot Snapshot } }
		cwLoadJSON(t, "v2-complete-wire.json", &f)
		for i := 0; i < 256; i++ {
			x := *f.Cases[i%len(f.Cases)].Snapshot.Pools[0].V2.Swap
			x.RawBalance0, x.RawBalance1 = cwAmount(i, "v2-balance0"), cwAmount(i, "v2-balance1")
			x.Price0CumulativeLast, x.Price1CumulativeLast = cwAmount(i, "v2-price0"), cwAmount(i, "v2-price1")
			x.BankBlockNumber = uint64(i)<<32 | uint64(i)
			x.BankBlockHash = "0x" + cwHex(i, "v2-bank")
			s := &x
			w, e := V2SwapToProto(s)
			if e != nil {
				t.Fatal(e)
			}
			cwCheck(t, "v2", i, cwV2(s), w, func(b []byte) (any, error) {
				m := new(pb.V2SwapState)
				e := proto.Unmarshal(b, m)
				if e != nil {
					return nil, e
				}
				return V2SwapFromProto(m)
			}, s)
		}
	})
	t.Run("v3", func(t *testing.T) {
		var s Pool
		cwLoadJSON(t, "v3-state.json", &s)
		for i := 0; i < 256; i++ {
			x := *s.V3
			x.Factory, x.CodeSHA256, x.FactoryCodeSHA256 = cwAddress(i, "v3-factory"), cwHex(i, "v3-code"), cwHex(i, "v3-factory-code")
			w, e := V3ToProto(&x)
			if e != nil {
				t.Fatal(e)
			}
			cwCheck(t, "v3", i, cwV3(&x), w, func(b []byte) (any, error) {
				m := new(pb.V3State)
				e := proto.Unmarshal(b, m)
				if e != nil {
					return nil, e
				}
				return V3FromProto(m)
			}, &x)
		}
	})
	t.Run("singleton", func(t *testing.T) {
		var f struct{ Pools []Pool }
		cwLoadJSON(t, "singleton-state.json", &f)
		var s *SingletonCLState
		for i := range f.Pools {
			if f.Pools[i].SingletonCL != nil {
				s = f.Pools[i].SingletonCL
				break
			}
		}
		if s == nil {
			t.Fatal("no singleton")
		}
		for i := 0; i < 256; i++ {
			x := *s
			x.ManagerCodeSHA256, x.PoolID = cwHex(i, "singleton-manager-code"), "0x"+cwHex(i, "singleton-pool")
			w, e := SingletonCLToProto(&x)
			if e != nil {
				t.Fatal(e)
			}
			cwCheck(t, "singleton", i, cwCL(&x), w, func(b []byte) (any, error) {
				m := new(pb.SingletonCLState)
				e := proto.Unmarshal(b, m)
				if e != nil {
					return nil, e
				}
				return SingletonCLFromProto(m)
			}, &x)
		}
	})
	t.Run("advanced", func(t *testing.T) {
		var f struct {
			Cases []struct{ Snapshot SingletonAdvancedState }
		}
		cwLoadJSON(t, "singleton-advanced-quotes.json", &f)
		for i := 0; i < 256; i++ {
			x := f.Cases[i%len(f.Cases)].Snapshot
			x.SnapshotBlockHash = "0x" + cwHex(i, "advanced-block")
			s := &x
			w, e := SingletonAdvancedToProto(s)
			if e != nil {
				t.Fatal(e)
			}
			cwCheck(t, "advanced", i, cwAdvanced(s), w, func(b []byte) (any, error) {
				m := new(pb.SingletonAdvancedState)
				e := proto.Unmarshal(b, m)
				if e != nil {
					return nil, e
				}
				return SingletonAdvancedFromProto(m)
			}, s)
		}
	})
	t.Run("infinity", func(t *testing.T) {
		var f struct{ Snapshot Snapshot }
		cwLoadJSON(t, "infinity-bin-wire.json", &f)
		s := f.Snapshot.Pools[0].InfinityBin
		for i := 0; i < 256; i++ {
			x := s.Clone()
			x.AppReserve0, x.AppReserve1 = cwAmount(i, "infinity-app0"), cwAmount(i, "infinity-app1")
			x.BlockNumber, x.BlockHash = uint64(i)<<40|uint64(i), "0x"+cwHex(i, "infinity-block")
			w, e := InfinityBinToProto(&x)
			if e != nil {
				t.Fatal(e)
			}
			cwCheck(t, "infinity", i, cwInfinity(&x), w, func(b []byte) (any, error) {
				m := new(pb.InfinityBinState)
				e := proto.Unmarshal(b, m)
				if e != nil {
					return nil, e
				}
				return InfinityBinFromProto(m)
			}, &x)
		}
	})
	t.Run("lfj", func(t *testing.T) {
		var f struct{ Vectors []struct{ Snapshot Snapshot } }
		cwLoadJSON(t, "lfj-v21-wire.json", &f)
		for i := 0; i < 256; i++ {
			x := f.Vectors[i%len(f.Vectors)].Snapshot.Pools[0].Lfj.Clone()
			x.CodeSHA256, x.BlockHash, x.BlockNumber = cwHex(i, "lfj-code"), "0x"+cwHex(i, "lfj-block"), uint64(i)
			s := &x
			w, e := LfjToProto(s)
			if e != nil {
				t.Fatal(e)
			}
			cwCheck(t, "lfj", i, cwLFJ(s), w, func(b []byte) (any, error) {
				m := new(pb.LfjState)
				e := proto.Unmarshal(b, m)
				if e != nil {
					return nil, e
				}
				return LfjFromProto(m)
			}, s)
		}
	})
	t.Run("slipstream", func(t *testing.T) {
		var f struct{ Vectors []struct{ Snapshot Snapshot } }
		cwLoadJSON(t, "slipstream-context-wire.json", &f)
		for i := 0; i < 256; i++ {
			x := f.Vectors[i%len(f.Vectors)].Snapshot.Pools[0].SlipstreamContext.Clone()
			x.RawBalance0, x.RawBalance1 = cwAmount(i, "slip-balance0"), cwAmount(i, "slip-balance1")
			x.BlockHash, x.BlockNumber = "0x"+cwHex(i, "slip-block"), uint64(i)<<32|uint64(i)
			s := &x
			w, e := SlipstreamStateToProto(s)
			if e != nil {
				t.Fatal(e)
			}
			cwCheck(t, "slipstream", i, cwSlip(s), w, func(b []byte) (any, error) {
				m := new(pb.SlipstreamState)
				e := proto.Unmarshal(b, m)
				if e != nil {
					return nil, e
				}
				return SlipstreamStateFromProto(m)
			}, s)
		}
	})
	t.Run("pancake_lm", func(t *testing.T) {
		var f struct{ Vectors []struct{ Snapshot Snapshot } }
		cwLoadJSON(t, "pancake-lm-wire.json", &f)
		for i := 0; i < 256; i++ {
			x := f.Vectors[i%len(f.Vectors)].Snapshot.Pools[0].PancakeLm.Clone()
			x.RawBalance0 = Amount(new(big.Int).Lsh(big.NewInt(1), 255).String())
			x.BlockHash, x.BlockNumber = "0x"+cwHex(i, "pancake-block"), uint64(i)<<32|uint64(i)
			s := &x
			w, e := PancakeLmStateToProto(s)
			if e != nil {
				t.Fatal(e)
			}
			cwCheck(t, "pancake_lm", i, cwLedger(s), w, func(b []byte) (any, error) {
				m := new(pb.PancakeLmState)
				e := proto.Unmarshal(b, m)
				if e != nil {
					return nil, e
				}
				return PancakeLmStateFromProto(m)
			}, s)
		}
	})
	t.Run("pancake_bsc_lm", func(t *testing.T) {
		var f struct{ Vectors []struct{ Snapshot Snapshot } }
		cwLoadJSON(t, "pancake-bsc4-wire.json", &f)
		for i := 0; i < 256; i++ {
			x := f.Vectors[i%len(f.Vectors)].Snapshot.Pools[0].PancakeBscLm.Clone()
			x.Ledger.RawBalance0 = Amount(new(big.Int).Lsh(big.NewInt(1), 255).String())
			x.Ledger.BlockHash, x.Ledger.BlockNumber = "0x"+cwHex(i, "bsc-block"), uint64(i)<<32|uint64(i)
			s := &x
			w, e := PancakeBscLmStateToProto(s)
			if e != nil {
				t.Fatal(e)
			}
			cwCheck(t, "pancake_bsc_lm", i, cwBSC(s), w, func(b []byte) (any, error) {
				m := new(pb.PancakeBscLmState)
				e := proto.Unmarshal(b, m)
				if e != nil {
					return nil, e
				}
				return PancakeBscLmStateFromProto(m)
			}, s)
		}
	})
}
func TestCWRejectExactWidthsAndMissingRequired(t *testing.T) {
	var f struct{ Cases []struct{ Snapshot Snapshot } }
	cwLoadJSON(t, "v2-complete-wire.json", &f)
	s := f.Cases[0].Snapshot.Pools[0].V2.Swap
	w, _ := V2SwapToProto(s)
	cases := []struct {
		name   string
		mutate func(*pb.V2SwapState)
		want   string
	}{{"missing clock", func(m *pb.V2SwapState) { m.BlockTimestampLast = nil }, "V2_SWAP_FIELD_REQUIRED"}, {"short amount", func(m *pb.V2SwapState) { m.RawBalance0.Uint256Be = []byte{1} }, "UINT256_REQUIRES_32_BE_BYTES"}, {"short hash", func(m *pb.V2SwapState) { m.BankBlockHash = []byte{1} }, "V2_SWAP_WIRE_WIDTH"}}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			m := proto.Clone(w).(*pb.V2SwapState)
			c.mutate(m)
			_, e := V2SwapFromProto(m)
			if e == nil || e.Error() != c.want {
				t.Fatalf("want %s got %v", c.want, e)
			}
		})
	}
}

func TestCWRejectMatrixExactErrors(t *testing.T) {
	tests := []struct {
		name string
		call func() error
		want string
	}{
		{"v3 missing amount", func() error {
			_, e := V3FromProto(&pb.V3State{CodeSha256: make([]byte, 32)})
			return e
		}, "V3_AMOUNT_REQUIRED"},
		{"singleton missing core", func() error {
			_, e := SingletonCLFromProto(&pb.SingletonCLState{})
			return e
		}, "SINGLETON_WIRE_REQUIRED"},
		{"advanced missing snapshot", func() error {
			_, e := SingletonAdvancedFromProto(&pb.SingletonAdvancedState{})
			return e
		}, "SINGLETON_ADVANCED_WIRE_REQUIRED"},
		{"infinity short digest", func() error {
			_, e := InfinityBinFromProto(&pb.InfinityBinState{})
			return e
		}, "INFINITY_BIN_WIRE_DIGEST_WIDTH"},
		{"lfj missing digest", func() error {
			_, e := LfjFromProto(&pb.LfjState{})
			return e
		}, "LFJ_WIRE_DIGEST_WIDTH"},
		{"slipstream missing core", func() error {
			_, e := SlipstreamStateFromProto(&pb.SlipstreamState{})
			return e
		}, "SLIPSTREAM_WIRE_CORE_REQUIRED"},
		{"pancake missing core", func() error {
			_, e := PancakeLmStateFromProto(&pb.PancakeLmState{})
			return e
		}, "PANCAKE_LM_WIRE_CORE_REQUIRED"},
		{"bsc missing ledger", func() error {
			_, e := PancakeBscLmStateFromProto(&pb.PancakeBscLmState{})
			return e
		}, "BSC4_LEDGER_REQUIRED"},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			if e := tc.call(); e == nil || e.Error() != tc.want {
				t.Fatalf("want %s, got %v", tc.want, e)
			}
		})
	}
}

// The available Rust/C++ fixtures are complete OnlineSnapshot messages. We
// extract the nested PoolState and compare its deterministic bytes with the
// independent field encoder. V3, SingletonCL and SingletonAdvanced have no
// standalone cross-language byte fixture in the repository.
func TestCWCrossLanguageFixedVectors(t *testing.T) {
	type vectorFile struct {
		Vectors []struct {
			Snapshot    Snapshot `json:"snapshot"`
			ProtobufHex string   `json:"protobuf_hex"`
		}
	}
	check := func(name, file string, pick func(*pb.PoolState) proto.Message, encode func(*Pool) cwWire) {
		t.Helper()
		var f vectorFile
		cwLoadJSON(t, file, &f)
		if len(f.Vectors) < 3 {
			t.Fatalf("%s has fewer than three fixed vectors", name)
		}
		for i := 0; i < 3; i++ {
			b, e := hex.DecodeString(f.Vectors[i].ProtobufHex)
			if e != nil {
				t.Fatal(e)
			}
			online := new(pb.OnlineSnapshot)
			if e = proto.Unmarshal(b, online); e != nil {
				t.Fatal(e)
			}
			if len(online.Pools) == 0 {
				t.Fatalf("%s vector %d has no pool", name, i)
			}
			want := encode(&f.Vectors[i].Snapshot.Pools[0])
			if got := cwMarshal(t, pick(online.Pools[0])); !bytes.Equal(got, want) {
				t.Fatalf("%s vector %d differs from independent fixture", name, i)
			}
		}
	}
	check("lfj", "lfj-v21-wire.json", func(p *pb.PoolState) proto.Message { return p.Lfj }, func(p *Pool) cwWire { return cwLFJ(p.Lfj) })
	check("slipstream", "slipstream-context-wire.json", func(p *pb.PoolState) proto.Message { return p.SlipstreamContext }, func(p *Pool) cwWire { return cwSlip(p.SlipstreamContext) })
	check("pancake_lm", "pancake-lm-wire.json", func(p *pb.PoolState) proto.Message { return p.PancakeLm }, func(p *Pool) cwWire { return cwLedger(p.PancakeLm) })
	check("pancake_bsc_lm", "pancake-bsc4-wire.json", func(p *pb.PoolState) proto.Message { return p.PancakeBscLm }, func(p *Pool) cwWire { return cwBSC(p.PancakeBscLm) })
	var v2 struct {
		Cases []struct {
			Snapshot    Snapshot `json:"snapshot"`
			ProtobufHex string   `json:"protobuf_hex"`
		}
	}
	cwLoadJSON(t, "v2-complete-wire.json", &v2)
	for i := 0; i < 3 && i < len(v2.Cases); i++ {
		b, e := hex.DecodeString(v2.Cases[i].ProtobufHex)
		if e != nil {
			t.Fatal(e)
		}
		online := new(pb.OnlineSnapshot)
		if e = proto.Unmarshal(b, online); e != nil || len(online.Pools) == 0 {
			t.Fatalf("v2 fixture decode: %v", e)
		}
		if got := cwMarshal(t, online.Pools[0].V2.GetSwap()); !bytes.Equal(got, cwV2(v2.Cases[i].Snapshot.Pools[0].V2.Swap)) {
			t.Fatalf("v2 fixed vector %d differs from independent fixture", i)
		}
	}

	var infinity struct {
		Snapshot    Snapshot `json:"snapshot"`
		ProtobufHex string   `json:"protobuf_hex"`
	}
	cwLoadJSON(t, "infinity-bin-wire.json", &infinity)
	b, e := hex.DecodeString(infinity.ProtobufHex)
	if e != nil {
		t.Fatal(e)
	}
	online := new(pb.OnlineSnapshot)
	if e = proto.Unmarshal(b, online); e != nil || len(online.Pools) == 0 {
		t.Fatalf("infinity fixture decode: %v", e)
	}
	if got := cwMarshal(t, online.Pools[0].InfinityBin); !bytes.Equal(got, cwInfinity(infinity.Snapshot.Pools[0].InfinityBin)) {
		t.Fatal("infinity fixed vector differs from independent fixture")
	}
}

type cwDraw struct {
	state   uint64
	amounts map[string]bool
	numbers map[uint64]bool
}

func cwNewDraw(seed uint64) *cwDraw {
	return &cwDraw{state: seed * 0xd6e8feb86659fd93, amounts: map[string]bool{}, numbers: map[uint64]bool{}}
}
func (r *cwDraw) next() uint64 {
	r.state += 0x9e3779b97f4a7c15
	z := r.state
	z = (z ^ (z >> 30)) * 0xbf58476d1ce4e5b9
	z = (z ^ (z >> 27)) * 0x94d049bb133111eb
	return z ^ (z >> 31)
}
func (r *cwDraw) count(n uint64) uint64 {
	if n == 0 {
		return 0
	}
	return r.next() % n
}
func (r *cwDraw) coin() bool { return r.next()&1 == 1 }
func (r *cwDraw) rangeU(lo, hi uint64) uint64 {
	width := hi - lo
	for {
		var off uint64
		switch r.count(24) {
		case 0:
			off = 0
		case 1:
			off = width
		case 2, 3, 4, 5, 6, 7:
			off = r.next() >> r.count(64)
			if off > width {
				off = width
			}
		default:
			if width == ^uint64(0) {
				off = r.next()
			} else {
				off = r.next() % (width + 1)
			}
		}
		v := lo + off
		if width < 256 || !r.numbers[v] {
			r.numbers[v] = true
			return v
		}
	}
}
func (r *cwDraw) wide() uint64          { return r.rangeU(0, ^uint64(0)) }
func (r *cwDraw) u32() uint32           { return uint32(r.wide()) }
func (r *cwDraw) small(n uint32) uint32 { return uint32(r.rangeU(0, uint64(n))) }
func (r *cwDraw) bytes(n int) []byte {
	b := make([]byte, n)
	for i := range b {
		b[i] = byte(r.next() >> uint((i%8)*8))
	}
	return b
}
func (r *cwDraw) hex(n int) string { return hex.EncodeToString(r.bytes(n)) }
func (r *cwDraw) address() string  { return "0x" + r.hex(20) }
func (r *cwDraw) hash() string     { return "0x" + r.hex(32) }
func (r *cwDraw) amount(n int) Amount {
	for {
		var b []byte
		switch r.count(16) {
		case 0:
			b = []byte{0}
		case 1:
			b = bytes.Repeat([]byte{255}, n)
		default:
			b = r.bytes(1 + int(r.count(uint64(n))))
		}
		v := new(big.Int).SetBytes(b).String()
		if !r.amounts[v] {
			r.amounts[v] = true
			return Amount(v)
		}
	}
}
func (r *cwDraw) nonzero(n int) Amount {
	for {
		a := r.amount(n)
		if a != "0" {
			return a
		}
	}
}
func (r *cwDraw) cumulative() string {
	switch r.count(16) {
	case 0:
		return strconv.FormatInt(-(1 << 55), 10)
	case 1:
		return strconv.FormatInt((1<<55)-1, 10)
	case 2:
		return "0"
	default:
		return strconv.FormatInt(int64(r.next())>>8, 10)
	}
}
func (r *cwDraw) net(gross Amount) string {
	g := cwInt(string(gross))
	m := new(big.Int).SetBytes(r.bytes(13))
	m.Mod(m, new(big.Int).Add(g, big.NewInt(1)))
	if r.coin() && m.Sign() > 0 {
		return "-" + m.String()
	}
	return m.String()
}
func cwRandomCore(r *cwDraw) ConcentratedState {
	spacing := int32(1 + r.count(512))
	span := int32(256) * spacing
	count := int32(1 + r.count(5))
	limit := int32(887272)/span - 1
	first := int32(r.count(uint64(2*limit-count+1))) - limit
	tick := first*span + int32(r.count(uint64(count*span)))
	lo, _ := SqrtRatioAtTick(tick)
	hi, _ := SqrtRatioAtTick(tick + 1)
	width := new(big.Int).Sub(hi, lo)
	price := new(big.Int).Add(lo, new(big.Int).Mod(new(big.Int).SetBytes(r.bytes(20)), width))
	words := make([]V3BitmapWord, 0, count)
	ticks := []V3Tick{}
	for pos := first; pos < first+count; pos++ {
		bm := big.NewInt(0)
		seen := map[uint64]bool{}
		bits := []int{}
		for j := 0; j < int(r.count(5)); j++ {
			bit := r.count(256)
			if seen[bit] {
				continue
			}
			seen[bit] = true
			bits = append(bits, int(bit))
			bm.SetBit(bm, int(bit), 1)
		}
		sort.Ints(bits)
		for _, bit := range bits {
			gross := r.nonzero(13)
			net := r.net(gross)
			ticks = append(ticks, V3Tick{Tick: (pos*256 + int32(bit)) * spacing, LiquidityGross: gross, LiquidityNet: net})
		}
		words = append(words, V3BitmapWord{WordPos: pos, Bitmap: Amount(bm.String())})
	}
	liq := r.amount(16)
	if len(ticks) > 0 {
		liq = Amount(new(big.Int).Add(new(big.Int).Lsh(big.NewInt(1), 126), cwInt(string(r.amount(15)))).String())
	}
	return ConcentratedState{SqrtPriceX96: Amount(price.String()), Tick: tick, Liquidity: liq, TickSpacing: spacing, MaxSteps: 1 + uint32(r.count(8192)), TickWords: words, Ticks: ticks}
}
func cwRandomV3(seed uint64) V3State {
	r := cwNewDraw(seed)
	c := cwRandomCore(r)
	s := V3State{SqrtPriceX96: c.SqrtPriceX96, Tick: c.Tick, Liquidity: c.Liquidity, TickSpacing: c.TickSpacing, MaxSteps: c.MaxSteps, TickWords: c.TickWords, Ticks: c.Ticks, Factory: r.address(), CodeSHA256: r.hex(32), FactoryCodeSHA256: r.hex(32)}
	s.FeeProtocol = r.u32()
	if r.coin() {
		s.FactoryCodeSHA256 = ""
	}
	if r.coin() {
		s.Implementation = r.address()
		s.ImplementationCodeSHA256 = r.hex(32)
	}
	if r.coin() {
		f := &V3SwapFeeState{FeeGrowthGlobal0X128: r.amount(32), FeeGrowthGlobal1X128: r.amount(32), ProtocolFees0: r.amount(16), ProtocolFees1: r.amount(16), Ticks: []V3TickFeeGrowth{}}
		for _, t := range s.Ticks {
			f.Ticks = append(f.Ticks, V3TickFeeGrowth{Tick: t.Tick, FeeGrowthOutside0X128: r.amount(32), FeeGrowthOutside1X128: r.amount(32)})
		}
		s.SwapFees = f
	}
	if r.coin() {
		card := uint32(1 + r.count(65000))
		bank := r.rangeU(0, ^uint64(0)/1000)
		o := &V3OracleState{BankUnixTimestamp: bank, ObservationIndex: uint32(r.count(uint64(card))), ObservationCardinality: card, ObservationCardinalityNext: card + 1 + uint32(r.count(uint64(65535-card))), Ticks: []V3TickOracle{}}
		o.LatestObservation = V3OracleObservation{BlockTimestamp: uint32(r.small(uint32(min64(bank, uint64(^uint32(0)))))), TickCumulative: r.cumulative(), SecondsPerLiquidityCumulativeX128: r.amount(20)}
		for _, t := range s.Ticks {
			o.Ticks = append(o.Ticks, V3TickOracle{Tick: t.Tick, TickCumulativeOutside: r.cumulative(), SecondsPerLiquidityOutsideX128: r.amount(20), SecondsOutside: r.u32()})
		}
		s.Oracle = o
	}
	return s
}
func min64(a, b uint64) uint64 {
	if a < b {
		return a
	}
	return b
}
func cwRandomSingleton(seed uint64) SingletonCLState {
	r := cwNewDraw(seed)
	c := cwRandomCore(r)
	return SingletonCLState{Manager: r.address(), ManagerCodeSHA256: r.hex(32), PoolID: r.hash(), LPFee: r.small(999999), ProtocolFee0: r.small(4000), ProtocolFee1: r.small(4000), Hooks: SingletonZeroAddress, Parameters: func() string {
		if r.coin() {
			return r.hash()
		}
		return ""
	}(), Core: c}
}
func cwRandomAdvanced(seed uint64) SingletonAdvancedState {
	r := cwNewDraw(seed)
	s := cwRandomSingleton(seed)
	v4 := r.coin()
	dynamic := r.coin()
	settlement := dynamic && r.coin()
	flags := uint32(0x100)
	if settlement {
		if v4 {
			flags = 0xcc
		} else {
			flags = 0xcc0
		}
	}
	s.Hooks = "0x" + r.hex(18) + fmt.Sprintf("%04x", flags)
	if v4 {
		s.Parameters = ""
	} else {
		s.Parameters = fmt.Sprintf("0x%060x%04x", s.Core.TickSpacing, flags)
	}
	limit := uint32(4000)
	if v4 {
		limit = 1000
	}
	s.ProtocolFee0 = r.small(limit)
	s.ProtocolFee1 = r.small(limit)
	a, b := r.address(), r.address()
	if a > b {
		a, b = b, a
	}
	out := SingletonAdvancedState{Protocol: func() string {
		if v4 {
			return "uniswap-v4"
		}
		return "pancake-infinity-cl"
	}(), Currency0: a, Currency1: b, KeyFee: s.LPFee, SnapshotBlockHash: r.hash(), Snapshot: s, HookModel: ""}
	if dynamic {
		out.KeyFee = SingletonDynamicFeeFlag
	}
	if settlement {
		if v4 {
			out.HookModel = V4SettlementHookModel
		} else {
			out.HookModel = InfinitySettlementHookModel
		}
	}
	id, e := out.KeyID()
	if e != nil {
		panic(e)
	}
	out.Snapshot.PoolID = id
	return out
}

func cwRandomInfinity(seed uint64) InfinityBinState {
	r := cwNewDraw(seed)
	binID := uint32(1 + r.count(0xfffffe))
	active := uint32(1 + r.count(0xfffffe))
	if active == binID {
		active = 1 + (active % 0xfffffe)
	}
	step := uint32(1 + r.count(100))
	bin2 := binID + 0x10000
	if bin2 > 0xfffffe {
		bin2 = binID - 0x10000
	}
	if bin2 < binID {
		binID, bin2 = bin2, binID
	}
	if active == binID || active == bin2 {
		active = 1 + (active % 0xfffffe)
		if active == binID || active == bin2 {
			active = 0xfffffe
		}
	}
	b := InfinityBinEntry{ID: binID, Reserve0: r.amount(16), Reserve1: r.amount(16), TotalShares: r.nonzero(32)}
	b2 := InfinityBinEntry{ID: bin2, Reserve0: r.amount(16), Reserve1: r.amount(16), TotalShares: r.nonzero(32)}
	high, middle := binID>>16, binID>>8
	high2, middle2 := bin2>>16, bin2>>8
	root := new(big.Int).SetBit(big.NewInt(0), int(high), 1)
	root.SetBit(root, int(high2), 1)
	s := InfinityBinState{Manager: r.address(), ManagerCodeSHA256: r.hex(32), Vault: r.address(), VaultCodeSHA256: r.hex(32), PoolID: r.hash(), Hooks: SingletonZeroAddress, Parameters: "0x" + hex.EncodeToString(new(big.Int).SetUint64(uint64(step)<<16).FillBytes(make([]byte, 32))), Token0CodeSHA256: "", Token1CodeSHA256: r.hex(32), BinStep: step, ActiveID: active, LPFee: r.small(100000), ProtocolFee0: r.small(4000), ProtocolFee1: r.small(4000), MaxBins: 2 + uint32(r.count(1023)), MaxTreeWords: 5, MaxSteps: 1 + uint32(r.count(4096)), TreeLevel0: Amount(root.String()), TreeLevel1: []InfinityBinTreeWord{{Index: high, Value: Amount(new(big.Int).Lsh(big.NewInt(1), uint(middle&255)).String())}, {Index: high2, Value: Amount(new(big.Int).Lsh(big.NewInt(1), uint(middle2&255)).String())}}, TreeLevel2: []InfinityBinTreeWord{{Index: middle, Value: Amount(new(big.Int).Lsh(big.NewInt(1), uint(binID&255)).String())}, {Index: middle2, Value: Amount(new(big.Int).Lsh(big.NewInt(1), uint(bin2&255)).String())}}, Bins: []InfinityBinEntry{b, b2}, AppReserve0: r.amount(32), AppReserve1: r.amount(32), ProtocolFees0: r.amount(32), ProtocolFees1: r.amount(32), BlockNumber: r.wide(), Timestamp: 1 + r.rangeU(0, ^uint64(0)/1000-1), BlockHash: r.hash()}
	if r.coin() {
		s.DetachedActive = &InfinityBinEntry{ID: active, Reserve0: r.amount(16), Reserve1: r.amount(16), TotalShares: "1000"}
	}
	return s
}
func cwRandomLFJ(seed uint64) LfjState {
	r := cwNewDraw(seed)
	timestamp := r.rangeU(0, (1<<40)-1)
	step := 1 + r.small(65534)
	n := int(r.count(8))
	ids := []uint32{}
	for len(ids) < n {
		id := 1 + r.small(0xfffffd)
		seen := false
		for _, x := range ids {
			if x == id {
				seen = true
			}
		}
		if !seen {
			ids = append(ids, id)
		}
	}
	sort.Slice(ids, func(i, j int) bool { return ids[i] < ids[j] })
	bins := make([]LfjBin, 0, n)
	sum0, sum1 := big.NewInt(0), big.NewInt(0)
	for _, id := range ids {
		a, b, sh := r.amount(15), r.amount(15), r.nonzero(32)
		bins = append(bins, LfjBin{ID: id, Reserve0: a, Reserve1: b, TotalShares: sh})
		sum0.Add(sum0, cwInt(string(a)))
		sum1.Add(sum1, cwInt(string(b)))
	}
	f0, f1 := r.amount(15), r.amount(15)
	sum0.Add(sum0, cwInt(string(f0)))
	sum1.Add(sum1, cwInt(string(f1)))
	idx := uint32(0)
	samples := []LfjOracle{}
	if r.coin() {
		idx = 1 + r.small(65534)
		length := idx
		age := min64(r.count(121), timestamp)
		data := new(big.Int).SetUint64(uint64(length))
		data.Or(data, new(big.Int).Lsh(new(big.Int).SetBytes(r.bytes(24)), 16))
		data.Or(data, new(big.Int).Lsh(new(big.Int).SetUint64(r.count(1+age)), 208))
		data.Or(data, new(big.Int).Lsh(new(big.Int).SetUint64(timestamp-age), 216))
		samples = []LfjOracle{{Index: idx, Data: Amount(data.String())}}
	}
	params := new(big.Int).Lsh(new(big.Int).SetUint64(uint64(idx)), 216)
	maxBins := uint32(1 + r.count(4096))
	if maxBins < uint32(n) {
		maxBins = uint32(n)
	}
	return LfjState{CodeSHA256: r.hex(32), Implementation: r.address(), ImplementationCodeSHA256: r.hex(32), Factory: r.address(), FactoryCodeSHA256: r.hex(32), Token0CodeSHA256: r.hex(32), Token1CodeSHA256: r.hex(32), BlockHash: r.hash(), BlockNumber: r.wide(), Timestamp: timestamp, BinStep: step, Parameters: Amount(params.String()), RawReserve0: Amount(sum0.String()), RawReserve1: Amount(sum1.String()), ProtocolFees0: f0, ProtocolFees1: f1, Bins: bins, OracleSamples: samples, MaxBins: maxBins, MaxSteps: 1 + uint32(r.count(8192))}
}

func TestCWGeneratedFieldIndependentStates(t *testing.T) {
	for seed := uint64(0); seed < 256; seed++ {
		s := cwRandomV2(seed)
		w, e := V2SwapToProto(&s)
		if e != nil {
			t.Fatalf("v2 seed %d rejected by Go: %v", seed, e)
		}
		cwCheck(t, "generated-v2", int(seed), cwV2(&s), w, func(b []byte) (any, error) {
			m := new(pb.V2SwapState)
			if e := proto.Unmarshal(b, m); e != nil {
				return nil, e
			}
			return V2SwapFromProto(m)
		}, &s)
	}
	var v3Combos [4]int
	for seed := uint64(0); seed < 256; seed++ {
		s := cwRandomV3(seed)
		w, e := V3ToProto(&s)
		if e != nil {
			exp := []int32{}
			for _, ww := range s.TickWords {
				q, _ := V3BitmapTicks(ww.WordPos, s.TickSpacing, cwInt(string(ww.Bitmap)))
				exp = append(exp, q...)
			}
			var bank uint64
			var latest uint32
			if s.Oracle != nil {
				bank = s.Oracle.BankUnixTimestamp
				latest = s.Oracle.LatestObservation.BlockTimestamp
			}
			t.Fatalf("v3 seed %d rejected by Go: %v tick=%d spacing=%d steps=%d words=%d ticks=%d exp=%v bank=%d latest=%d", seed, e, s.Tick, s.TickSpacing, s.MaxSteps, len(s.TickWords), len(s.Ticks), exp, bank, latest)
		}
		cwCheck(t, "generated-v3", int(seed), cwV3(&s), w, func(b []byte) (any, error) {
			m := new(pb.V3State)
			if e := proto.Unmarshal(b, m); e != nil {
				return nil, e
			}
			return V3FromProto(m)
		}, &s)
		v3Combos[2*boolInt(s.SwapFees != nil)+boolInt(s.Oracle != nil)]++
	}
	if v3Combos[0] == 0 || v3Combos[1] == 0 || v3Combos[2] == 0 || v3Combos[3] == 0 {
		t.Fatalf("v3 optional combinations missing: %v", v3Combos)
	}
	var singletonParams, advancedModes, infinityDetached, lfjVectors, slipKinds [4]int
	for seed := uint64(0); seed < 256; seed++ {
		s := cwRandomSingleton(seed)
		w, e := SingletonCLToProto(&s)
		if e != nil {
			t.Fatalf("singleton seed %d rejected by Go: %v", seed, e)
		}
		cwCheck(t, "generated-singleton", int(seed), cwCL(&s), w, func(b []byte) (any, error) {
			m := new(pb.SingletonCLState)
			if e := proto.Unmarshal(b, m); e != nil {
				return nil, e
			}
			return SingletonCLFromProto(m)
		}, &s)
		if s.Parameters == "" {
			singletonParams[0]++
		} else {
			singletonParams[1]++
		}
		a := cwRandomAdvanced(seed)
		aw, e := SingletonAdvancedToProto(&a)
		if e != nil {
			t.Fatalf("advanced seed %d rejected by Go: %v", seed, e)
		}
		cwCheck(t, "generated-advanced", int(seed), cwAdvanced(&a), aw, func(b []byte) (any, error) {
			m := new(pb.SingletonAdvancedState)
			if e := proto.Unmarshal(b, m); e != nil {
				return nil, e
			}
			return SingletonAdvancedFromProto(m)
		}, &a)
		mode := 0
		if a.Protocol == "pancake-infinity-cl" {
			mode = 1
		}
		if a.KeyFee == SingletonDynamicFeeFlag {
			mode += 2
		}
		advancedModes[mode]++
	}
	for seed := uint64(0); seed < 256; seed++ {
		s := cwRandomInfinity(seed)
		w, e := InfinityBinToProto(&s)
		if e != nil {
			t.Fatalf("infinity seed %d rejected by Go: %v active=%d bin=%d maxbins=%d maxwords=%d levels=%d/%d cond=%v", seed, e, s.ActiveID, s.Bins[0].ID, s.MaxBins, s.MaxTreeWords, len(s.TreeLevel1), len(s.TreeLevel2), s.ActiveID > 0xfffffe || len(s.Bins) > int(s.MaxBins) || 1+len(s.TreeLevel1)+len(s.TreeLevel2) > int(s.MaxTreeWords))
		}
		cwCheck(t, "generated-infinity", int(seed), cwInfinity(&s), w, func(b []byte) (any, error) {
			m := new(pb.InfinityBinState)
			if e := proto.Unmarshal(b, m); e != nil {
				return nil, e
			}
			return InfinityBinFromProto(m)
		}, &s)
		if s.DetachedActive != nil {
			infinityDetached[1]++
		} else {
			infinityDetached[0]++
		}
		s2 := cwRandomLFJ(seed)
		lw, e := LfjToProto(&s2)
		if e != nil {
			t.Fatalf("lfj seed %d rejected by Go: %v", seed, e)
		}
		cwCheck(t, "generated-lfj", int(seed), cwLFJ(&s2), lw, func(b []byte) (any, error) {
			m := new(pb.LfjState)
			if e := proto.Unmarshal(b, m); e != nil {
				return nil, e
			}
			return LfjFromProto(m)
		}, &s2)
		if len(s2.Bins) == 0 {
			lfjVectors[0]++
		} else {
			lfjVectors[1]++
		}
		if len(s2.OracleSamples) > 0 {
			lfjVectors[2]++
		}
		bsc := cwRandomBSC(seed)
		bw, e := PancakeBscLmStateToProto(&bsc)
		if e != nil {
			t.Fatalf("bsc seed %d rejected by Go: %v", seed, e)
		}
		cwCheck(t, "generated-bsc", int(seed), cwBSC(&bsc), bw, func(b []byte) (any, error) {
			m := new(pb.PancakeBscLmState)
			if e := proto.Unmarshal(b, m); e != nil {
				return nil, e
			}
			return PancakeBscLmStateFromProto(m)
		}, &bsc)
		pancake := bsc.Ledger.Clone()
		pancake.PoolTemplateSHA256, pancake.FactoryTemplateSHA256 = PancakePoolTemplate, PancakeFactoryTemplate
		pancake.Lm.TemplateSHA256, pancake.MasterChef.TemplateSHA256 = PancakeLmTemplate, PancakeChefTemplate
		pw, e := PancakeLmStateToProto(&pancake)
		if e != nil {
			t.Fatalf("pancake lm seed %d rejected by Go: %v", seed, e)
		}
		cwCheck(t, "generated-pancake-lm", int(seed), cwLedger(&pancake), pw, func(b []byte) (any, error) {
			m := new(pb.PancakeLmState)
			if e := proto.Unmarshal(b, m); e != nil {
				return nil, e
			}
			return PancakeLmStateFromProto(m)
		}, &pancake)
		slip := cwRandomSlipstream(seed)
		sw, e := SlipstreamStateToProto(&slip)
		if e != nil {
			t.Fatalf("slipstream seed %d rejected by Go: %v", seed, e)
		}
		cwCheck(t, "generated-slipstream", int(seed), cwSlip(&slip), sw, func(b []byte) (any, error) {
			m := new(pb.SlipstreamState)
			if e := proto.Unmarshal(b, m); e != nil {
				return nil, e
			}
			return SlipstreamStateFromProto(m)
		}, &slip)
		if slip.SwapFeeModule.Kind == "none" {
			slipKinds[0]++
		}
		if slip.SwapFeeModule.Kind == "custom" {
			slipKinds[1]++
		}
		if slip.SwapFeeModule.Kind == "dynamic" {
			slipKinds[2]++
		}
	}
	if singletonParams[0] == 0 || singletonParams[1] == 0 || advancedModes[0] == 0 || advancedModes[1] == 0 || advancedModes[2] == 0 || advancedModes[3] == 0 || infinityDetached[0] == 0 || infinityDetached[1] == 0 || lfjVectors[0] == 0 || lfjVectors[1] == 0 || lfjVectors[2] == 0 || slipKinds[0] == 0 || slipKinds[1] == 0 || slipKinds[2] == 0 {
		t.Fatalf("optional combinations missing singleton=%v advanced=%v infinity=%v lfj=%v slip=%v", singletonParams, advancedModes, infinityDetached, lfjVectors, slipKinds)
	}
}
func boolInt(v bool) int {
	if v {
		return 1
	}
	return 0
}

func cwRandomBSC(seed uint64) PancakeBscLmState {
	r := cwNewDraw(seed)
	core := cwRandomV3(seed)
	core.SwapFees, core.Oracle = nil, nil
	core.Implementation, core.ImplementationCodeSHA256 = "", ""
	if core.FactoryCodeSHA256 == "" {
		core.FactoryCodeSHA256 = r.hex(32)
	}
	core.FeeProtocol = uint32(r.count(10001))<<16 | uint32(r.count(10001))
	flags := func() []PancakeBscLmFlag {
		out := make([]PancakeBscLmFlag, 0, len(core.Ticks))
		for _, t := range core.Ticks {
			out = append(out, PancakeBscLmFlag{Tick: t.Tick, Migrated: r.coin()})
		}
		return out
	}
	slots := func() []PancakeLmTick {
		out := make([]PancakeLmTick, 0, len(core.Ticks))
		for _, t := range core.Ticks {
			g := r.nonzero(13)
			out = append(out, PancakeLmTick{Tick: t.Tick, LiquidityGross: g, LiquidityNet: r.net(g), RewardGrowthOutside: r.amount(32)})
		}
		return out
	}
	localFlags := flags()
	pred := make([]PancakeBscLmPredecessor, 3)
	for i := range pred {
		pred[i] = PancakeBscLmPredecessor{Address: r.address(), CodeSHA256: r.hex(32), TemplateSHA256: BscPredecessorTemplates[i], Ticks: slots()}
		if len(core.Ticks) == 0 {
			pred[i].Ticks = nil
		}
		if i > 0 {
			pred[i].Flags = flags()
		} else {
			pred[i].Flags = []PancakeBscLmFlag{}
		}
	}
	pa, ta, rate := r.nonzero(16), r.nonzero(16), r.nonzero(16)
	end := r.amount(32)
	chef := PancakeMasterChef{Address: r.address(), CodeSHA256: r.hex(32), TemplateSHA256: BscChefTemplate, Cake: r.address(), Weth: r.address(), PositionManager: r.address(), PoolPid: r.nonzero(32), PoolAddress: r.address(), PoolToken0: r.address(), PoolToken1: r.address(), PoolFee: r.small(999999), PoolAllocPoint: pa, TotalAllocPoint: ta, LatestPeriodCakePerSecond: rate, LatestPeriodEndTime: end, ViewRewardPerSecond: Amount(new(big.Int).Div(new(big.Int).Mul(cwInt(string(rate)), cwInt(string(pa))), cwInt(string(ta))).String()), ViewEndTime: end}
	lm := PancakeLm{Address: r.address(), CodeSHA256: r.hex(32), TemplateSHA256: BscLmTemplate, Pool: chef.PoolAddress, MasterChef: chef.Address, RewardGrowthGlobal: r.amount(32), Liquidity: Amount(new(big.Int).Add(new(big.Int).Lsh(big.NewInt(1), 125), cwInt(string(r.amount(15)))).String()), LastRewardTimestamp: r.u32(), Ticks: slots()}
	if len(core.Ticks) == 0 {
		lm.Ticks = nil
	}
	ledgerTicks := make([]PancakeLedgerTick, 0, len(core.Ticks))
	for _, t := range core.Ticks {
		ledgerTicks = append(ledgerTicks, PancakeLedgerTick{Tick: t.Tick, LiquidityGross: t.LiquidityGross, LiquidityNet: t.LiquidityNet, FeeGrowthOutside0: r.amount(32), FeeGrowthOutside1: r.amount(32), TickCumulativeOutside: r.cumulative(), SecondsPerLiquidityOutsideX128: r.amount(20), SecondsOutside: r.u32(), Initialized: true})
	}
	card := uint32(1 + r.count(7))
	idx := uint32(r.count(uint64(card)))
	next := card + uint32(r.count(5))
	obs := make([]PancakeObservation, next)
	for i := range obs {
		init := i == 0 || uint32(i) == idx || r.coin()
		obs[i] = PancakeObservation{Initialized: init}
		if init {
			obs[i].BlockTimestamp = r.u32()
			obs[i].TickCumulative = r.cumulative()
			obs[i].SecondsPerLiquidityCumulativeX128 = r.amount(20)
		} else {
			obs[i].BlockTimestamp = uint32(r.count(2))
			obs[i].TickCumulative = "0"
			obs[i].SecondsPerLiquidityCumulativeX128 = "0"
		}
	}
	raw0, raw1 := r.amount(32), r.amount(32)
	ledger := PancakeLmState{Tick: core.Tick, FeeProtocol: core.FeeProtocol, MaxLiquidityPerTick: cwMaxLiquidity(core.TickSpacing), Core: &core, PoolTemplateSHA256: BscPoolTemplate, FactoryTemplateSHA256: BscFactoryTemplate, Token0CodeSHA256: r.hex(32), Token1CodeSHA256: r.hex(32), FactoryRegistered: true, MasterChef: chef, Lm: lm, RawBalance0: raw0, RawBalance1: raw1, ProtocolFees0: Amount(new(big.Int).Mod(cwInt(string(r.amount(16))), new(big.Int).Add(cwInt(string(raw0)), big.NewInt(1))).String()), ProtocolFees1: Amount(new(big.Int).Mod(cwInt(string(r.amount(16))), new(big.Int).Add(cwInt(string(raw1)), big.NewInt(1))).String()), FeeGrowthGlobal0: r.amount(32), FeeGrowthGlobal1: r.amount(32), ObservationIndex: idx, ObservationCardinality: card, ObservationCardinalityNext: next, Unlocked: true, Ticks: ledgerTicks, Observations: obs, BlockHash: r.hash(), BlockNumber: r.wide(), Timestamp: r.rangeU(0, ^uint64(0)/1000), MaxObservations: 16 + uint32(r.count(4081)), Derived: r.coin()}
	return PancakeBscLmState{Ledger: ledger, Initialization: r.coin(), Flags: localFlags, Predecessors: pred}
}
func cwMaxLiquidity(spacing int32) Amount {
	n := int64((MaxV3Tick / spacing) - (MinV3Tick / spacing) + 1)
	return Amount(new(big.Int).Div(new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 128), big.NewInt(1)), big.NewInt(n)).String())
}

func cwRandomDynamic(r *cwDraw) *SlipstreamDynamicFee {
	return &SlipstreamDynamicFee{BaseFee: r.small(30000), FeeCap: r.small(50000), ScalingFactor: r.rangeU(0, 1_000_000_000_000_000_000), InitialFeeEnabled: r.coin(), InitialFee: r.small(50000), DefaultScalingFactor: r.rangeU(0, 1_000_000_000_000_000_000), DefaultFeeCap: r.small(50000), SecondsAgo: 2 + uint32(r.count(131068))}
}
func cwRandomModule(r *cwDraw, factory string, swap bool) SlipstreamModule {
	k := uint64(2)
	if swap {
		k = 3
	}
	var kind string
	switch r.count(k) {
	case 0:
		kind = "none"
	case 1:
		kind = "custom"
	default:
		kind = "dynamic"
	}
	m := SlipstreamModule{Kind: kind, Factory: factory, Address: SingletonZeroAddress}
	if kind != "none" {
		m.Address = r.address()
		m.CodeSHA256 = r.hex(32)
	} else {
		m.Factory = SingletonZeroAddress
	}
	switch kind {
	case "custom":
		if swap {
			m.TemplateSHA256 = SlipstreamCustomSwapTemplate
			m.CustomFee = r.small(30000)
		} else {
			m.TemplateSHA256 = SlipstreamCustomUnstakedTemplate
			m.CustomFee = r.small(500000)
		}
	case "dynamic":
		m.TemplateSHA256 = SlipstreamDynamicSwapTemplate
		m.Dynamic = cwRandomDynamic(r)
	}
	return m
}
func cwRandomSlipstream(seed uint64) SlipstreamState {
	r := cwNewDraw(seed)
	core := cwRandomV3(seed)
	core.FeeProtocol = 0
	core.SwapFees = nil
	core.Oracle = nil
	if core.FactoryCodeSHA256 == "" {
		core.FactoryCodeSHA256 = r.hex(32)
	}
	core.Implementation = r.address()
	core.ImplementationCodeSHA256 = r.hex(32)
	swap := cwRandomModule(r, core.Factory, true)
	unstaked := cwRandomModule(r, core.Factory, false)
	dynamic := swap.Dynamic != nil
	originCount := int(r.count(6))
	if dynamic && originCount == 0 {
		originCount = 1
	}
	origins := make([]SlipstreamOrigin, originCount)
	for i := range origins {
		origins[i] = SlipstreamOrigin{Origin: r.address(), Discount: 0, ViewSwapFee: r.small(100000), ViewUnstakedFee: r.small(1000000)}
		if dynamic {
			origins[i].Discount = r.small(500000)
		}
	}
	viewOrigin := r.address()
	if dynamic {
		viewOrigin = origins[int(r.count(uint64(len(origins))))].Origin
	}
	ts := 1000 + r.rangeU(0, ^uint64(0)/1000-1001)
	obs := []SlipstreamObservation{{BlockTimestamp: uint32(ts - 10), TickCumulative: r.cumulative(), SecondsPerLiquidityCumulativeX128: r.amount(20), Initialized: true}, {BlockTimestamp: 0, TickCumulative: "0", SecondsPerLiquidityCumulativeX128: "0", Initialized: false}, {BlockTimestamp: 0, TickCumulative: "0", SecondsPerLiquidityCumulativeX128: "0", Initialized: false}}
	ticks := make([]SlipstreamTick, 0, len(core.Ticks))
	for _, t := range core.Ticks {
		g := t.LiquidityGross
		st := r.net(g)
		ticks = append(ticks, SlipstreamTick{Tick: t.Tick, LiquidityGross: g, LiquidityNet: t.LiquidityNet, StakedLiquidityNet: st, FeeGrowthOutside0: r.amount(32), FeeGrowthOutside1: r.amount(32), RewardGrowthOutside: r.amount(32), TickCumulativeOutside: r.cumulative(), SecondsPerLiquidityOutsideX128: r.amount(20), SecondsOutside: r.u32(), Initialized: true})
	}
	stake := r.amount(16)
	if len(core.Ticks) > 0 {
		stake = Amount(new(big.Int).Add(new(big.Int).Lsh(big.NewInt(1), 124), cwInt(string(r.amount(15)))).String())
	} else {
		stake = Amount(new(big.Int).Mod(cwInt(string(stake)), new(big.Int).Add(cwInt(string(core.Liquidity)), big.NewInt(1))).String())
	}
	s := SlipstreamState{Core: &core, ImplementationTemplateSHA256: SlipstreamImplementationTemplate, FactoryTemplateSHA256: SlipstreamFactoryTemplate, Token0CodeSHA256: r.hex(32), Token1CodeSHA256: r.hex(32), FactoryVoter: r.address(), VoterCodeSHA256: SlipstreamVoterSHA256, VoterGauge: r.address(), VoterGaugeAlive: r.coin(), FactoryDefaultFee: 1 + uint32(r.count(100000)), FactoryDefaultUnstakedFee: r.small(500000), FactoryRegistered: true, SwapFeeModule: swap, UnstakedFeeModule: unstaked, Origins: origins, ViewOrigin: viewOrigin, ViewSwapFee: r.small(100000), ViewUnstakedFee: r.small(1000000), RawBalance0: r.amount(32), RawBalance1: r.amount(32), FeeGrowthGlobal0: r.amount(32), FeeGrowthGlobal1: r.amount(32), RewardGrowthGlobal: r.amount(32), GaugeFees0: r.amount(16), GaugeFees1: r.amount(16), RewardRate: r.amount(32), RewardReserve: r.amount(32), PeriodFinish: r.amount(32), Rollover: r.amount(32), StakedLiquidity: stake, LastUpdated: r.u32(), MaxLiquidityPerTick: cwMaxLiquidity(core.TickSpacing), Gauge: r.address(), NFT: r.address(), FactoryRegistry: r.address(), ObservationIndex: 0, ObservationCardinality: 2, ObservationCardinalityNext: 3, Unlocked: true, Ticks: ticks, Observations: obs, BlockHash: r.hash(), BlockNumber: r.wide(), Timestamp: ts, MaxObservations: 16 + uint32(r.count(4081)), Derived: r.coin()}
	return s
}

func cwRandomV2(seed uint64) V2SwapState {
	r := cwNewDraw(seed)
	code := V2CompleteFactoryCodeSHA256
	if r.coin() {
		code = PancakeV2FactoryCodeSHA256
	}
	return V2SwapState{RawBalance0: r.amount(32), RawBalance1: r.amount(32), BlockTimestampLast: r.u32(), Price0CumulativeLast: r.amount(32), Price1CumulativeLast: r.amount(32), Unlocked: true, FactoryCodeSHA256: code, BankBlockNumber: r.wide(), BankBlockHash: r.hash(), BankUnixTimestamp: r.rangeU(0, ^uint64(0)/1000)}
}

func TestCWRejectFromLegalMessagesTable(t *testing.T) {
	type row struct {
		name, want string
		run        func() error
	}
	v3 := cwRandomV3(901)
	v3w, _ := V3ToProto(&v3)
	rows := []row{
		{"v3 code width", "V3_CODE_IDENTITY", func() error {
			m := proto.Clone(v3w).(*pb.V3State)
			m.CodeSha256 = []byte{1}
			_, e := V3FromProto(m)
			return e
		}},
		{"v3 amount width", "UINT256_REQUIRES_32_BE_BYTES", func() error {
			m := proto.Clone(v3w).(*pb.V3State)
			m.SqrtPriceX96.Uint256Be = []byte{1}
			_, e := V3FromProto(m)
			return e
		}},
	}
	cl := cwRandomSingleton(902)
	clw, _ := SingletonCLToProto(&cl)
	rows = append(rows,
		row{"singleton manager width", "SINGLETON_WIRE_REQUIRED", func() error {
			m := proto.Clone(clw).(*pb.SingletonCLState)
			m.ManagerCodeSha256 = []byte{1}
			_, e := SingletonCLFromProto(m)
			return e
		}},
		row{"singleton pool width", "SINGLETON_WIRE_REQUIRED", func() error {
			m := proto.Clone(clw).(*pb.SingletonCLState)
			m.PoolId = []byte{1}
			_, e := SingletonCLFromProto(m)
			return e
		}},
	)
	adv := cwRandomAdvanced(903)
	advw, _ := SingletonAdvancedToProto(&adv)
	rows = append(rows, row{"advanced block width", "SINGLETON_ADVANCED_WIRE_REQUIRED", func() error {
		m := proto.Clone(advw).(*pb.SingletonAdvancedState)
		m.SnapshotBlockHash = []byte{1}
		_, e := SingletonAdvancedFromProto(m)
		return e
	}})
	inf := cwRandomInfinity(904)
	infw, _ := InfinityBinToProto(&inf)
	rows = append(rows, row{"infinity manager hash width", "INFINITY_BIN_WIRE_DIGEST_WIDTH", func() error {
		m := proto.Clone(infw).(*pb.InfinityBinState)
		m.ManagerCodeSha256 = []byte{1}
		_, e := InfinityBinFromProto(m)
		return e
	}})
	lf := cwRandomLFJ(905)
	lfw, _ := LfjToProto(&lf)
	rows = append(rows, row{"lfj code hash width", "LFJ_WIRE_DIGEST_WIDTH", func() error {
		m := proto.Clone(lfw).(*pb.LfjState)
		m.CodeSha256 = []byte{1}
		_, e := LfjFromProto(m)
		return e
	}}, row{"lfj missing block", "LFJ_WIRE_BANK_REQUIRED", func() error {
		m := proto.Clone(lfw).(*pb.LfjState)
		m.BlockNumber = nil
		_, e := LfjFromProto(m)
		return e
	}})
	sl := cwRandomSlipstream(906)
	slw, _ := SlipstreamStateToProto(&sl)
	rows = append(rows, row{"slip core missing", "SLIPSTREAM_WIRE_CORE_REQUIRED", func() error {
		m := proto.Clone(slw).(*pb.SlipstreamState)
		m.Core = nil
		_, e := SlipstreamStateFromProto(m)
		return e
	}}, row{"slip block hash width", "SLIPSTREAM_WIRE_DIGEST_WIDTH", func() error {
		m := proto.Clone(slw).(*pb.SlipstreamState)
		m.BlockHash = []byte{1}
		_, e := SlipstreamStateFromProto(m)
		return e
	}})
	bs := cwRandomBSC(907)
	bsw, _ := PancakeBscLmStateToProto(&bs)
	rows = append(rows, row{"bsc init missing", "BSC4_LEDGER_REQUIRED", func() error {
		m := proto.Clone(bsw).(*pb.PancakeBscLmState)
		m.Initialization = nil
		_, e := PancakeBscLmStateFromProto(m)
		return e
	}}, row{"bsc predecessor hash width", "BSC4_PREDECESSOR_REQUIRED", func() error {
		m := proto.Clone(bsw).(*pb.PancakeBscLmState)
		m.Predecessors[0].CodeSha256 = []byte{1}
		_, e := PancakeBscLmStateFromProto(m)
		return e
	}})
	for _, x := range rows {
		t.Run(x.name, func(t *testing.T) {
			if e := x.run(); e == nil || e.Error() != x.want {
				t.Fatalf("want %s got %v", x.want, e)
			}
		})
	}
}

type cwWireDecode func(proto.Message) error
type cwFieldMessage struct {
	name   string
	msg    proto.Message
	decode cwWireDecode
}

func cwLegalFieldMessages() []cwFieldMessage {
	v2 := cwRandomV2(1001)
	v2w, _ := V2SwapToProto(&v2)
	var v3 V3State
	for seed := uint64(1002); ; seed++ {
		v3 = cwRandomV3(seed)
		if v3.SwapFees != nil && v3.Oracle != nil && len(v3.Ticks) > 0 {
			break
		}
	}
	v3w, _ := V3ToProto(&v3)
	cl := cwRandomSingleton(1003)
	clw, _ := SingletonCLToProto(&cl)
	ad := cwRandomAdvanced(1004)
	adw, _ := SingletonAdvancedToProto(&ad)
	var inf InfinityBinState
	for seed := uint64(1005); ; seed++ {
		inf = cwRandomInfinity(seed)
		if inf.DetachedActive != nil {
			break
		}
	}
	infw, _ := InfinityBinToProto(&inf)
	var lf LfjState
	for seed := uint64(1006); ; seed++ {
		lf = cwRandomLFJ(seed)
		if len(lf.Bins) > 0 && len(lf.OracleSamples) > 0 {
			break
		}
	}
	lfw, _ := LfjToProto(&lf)
	var sl SlipstreamState
	for seed := uint64(1007); ; seed++ {
		sl = cwRandomSlipstream(seed)
		if sl.SwapFeeModule.Dynamic != nil && len(sl.Ticks) > 0 && len(sl.Origins) > 0 {
			break
		}
	}
	slw, _ := SlipstreamStateToProto(&sl)
	var bs PancakeBscLmState
	for seed := uint64(1008); ; seed++ {
		bs = cwRandomBSC(seed)
		if len(bs.Ledger.Ticks) > 0 {
			break
		}
	}
	pancake := bs.Ledger.Clone()
	pancake.PoolTemplateSHA256, pancake.FactoryTemplateSHA256 = PancakePoolTemplate, PancakeFactoryTemplate
	pancake.Lm.TemplateSHA256, pancake.MasterChef.TemplateSHA256 = PancakeLmTemplate, PancakeChefTemplate
	lmw, _ := PancakeLmStateToProto(&pancake)
	bsw, _ := PancakeBscLmStateToProto(&bs)
	return []cwFieldMessage{
		{"V2SwapState", v2w, func(m proto.Message) error { _, e := V2SwapFromProto(m.(*pb.V2SwapState)); return e }},
		{"V3State", v3w, func(m proto.Message) error { _, e := V3FromProto(m.(*pb.V3State)); return e }},
		{"SingletonCLState", clw, func(m proto.Message) error { _, e := SingletonCLFromProto(m.(*pb.SingletonCLState)); return e }},
		{"SingletonAdvancedState", adw, func(m proto.Message) error {
			_, e := SingletonAdvancedFromProto(m.(*pb.SingletonAdvancedState))
			return e
		}},
		{"InfinityBinState", infw, func(m proto.Message) error { _, e := InfinityBinFromProto(m.(*pb.InfinityBinState)); return e }},
		{"LfjState", lfw, func(m proto.Message) error { _, e := LfjFromProto(m.(*pb.LfjState)); return e }},
		{"SlipstreamState", slw, func(m proto.Message) error { _, e := SlipstreamStateFromProto(m.(*pb.SlipstreamState)); return e }},
		{"PancakeLmState", lmw, func(m proto.Message) error { _, e := PancakeLmStateFromProto(m.(*pb.PancakeLmState)); return e }},
		{"PancakeBscLmState", bsw, func(m proto.Message) error { _, e := PancakeBscLmStateFromProto(m.(*pb.PancakeBscLmState)); return e }},
	}
}
func cwWalkFieldPaths(m protoreflect.Message, prefix string, out *[]string) {
	fs := m.Descriptor().Fields()
	for i := 0; i < fs.Len(); i++ {
		fd := fs.Get(i)
		path := prefix + string(fd.Name())
		*out = append(*out, path)
		if fd.IsList() && fd.Message() != nil && m.Get(fd).List().Len() > 0 {
			cwWalkFieldPaths(m.Get(fd).List().Get(0).Message(), path+"[0].", out)
		} else if fd.Message() != nil && fd.Message().Name() != "Amount" && m.Has(fd) {
			cwWalkFieldPaths(m.Get(fd).Message(), path+".", out)
		}
	}
}
func cwPathParts(path string) []string {
	out := []string{}
	for _, p := range strings.Split(path, ".") {
		if i := strings.Index(p, "["); i >= 0 {
			out = append(out, p[:i])
		} else {
			out = append(out, p)
		}
	}
	return out
}
func cwLocate(m protoreflect.Message, path string) (protoreflect.Message, protoreflect.FieldDescriptor, bool) {
	parts := cwPathParts(path)
	cur := m
	for i, name := range parts {
		fd := cur.Descriptor().Fields().ByName(protoreflect.Name(name))
		if fd == nil {
			return nil, nil, false
		}
		if i == len(parts)-1 {
			return cur, fd, true
		}
		v := cur.Get(fd)
		if fd.IsList() {
			if v.List().Len() == 0 {
				return nil, nil, false
			}
			cur = v.List().Get(0).Message()
		} else {
			if !cur.Has(fd) {
				return nil, nil, false
			}
			cur = v.Message()
		}
	}
	return nil, nil, false
}
func cwErrText(e error) string {
	if e == nil {
		return "ACCEPT"
	}
	return e.Error()
}

var cwClearExpected = map[string]string{
	"V2SwapState|raw_balance0":                                                       "V2_SWAP_AMOUNT_REQUIRED",
	"V2SwapState|raw_balance1":                                                       "V2_SWAP_AMOUNT_REQUIRED",
	"V2SwapState|block_timestamp_last":                                               "V2_SWAP_FIELD_REQUIRED",
	"V2SwapState|price0_cumulative_last":                                             "V2_SWAP_AMOUNT_REQUIRED",
	"V2SwapState|price1_cumulative_last":                                             "V2_SWAP_AMOUNT_REQUIRED",
	"V2SwapState|unlocked":                                                           "V2_SWAP_LOCKED",
	"V2SwapState|factory_code_sha256":                                                "V2_SWAP_WIRE_WIDTH",
	"V2SwapState|bank_block_number":                                                  "V2_SWAP_FIELD_REQUIRED",
	"V2SwapState|bank_block_hash":                                                    "V2_SWAP_WIRE_WIDTH",
	"V2SwapState|bank_unix_timestamp":                                                "V2_SWAP_FIELD_REQUIRED",
	"V3State|sqrt_price_x96":                                                         "V3_AMOUNT_REQUIRED",
	"V3State|tick":                                                                   "V3_PRICE_TICK_MISMATCH",
	"V3State|liquidity":                                                              "V3_AMOUNT_REQUIRED",
	"V3State|tick_spacing":                                                           "V3_STATE_LIMIT",
	"V3State|factory":                                                                "V3_FACTORY_IDENTITY",
	"V3State|code_sha256":                                                            "V3_CODE_IDENTITY",
	"V3State|max_steps":                                                              "V3_STATE_LIMIT",
	"V3State|tick_words":                                                             "V3_STATE_LIMIT",
	"V3State|tick_words[0].word_pos":                                                 "V3_BITMAP_SEQUENCE",
	"V3State|tick_words[0].bitmap":                                                   "V3_AMOUNT_REQUIRED",
	"V3State|ticks":                                                                  "V3_SWAP_FEE_TICKS",
	"V3State|ticks[0].tick":                                                          "V3_ORACLE_TICKS",
	"V3State|ticks[0].liquidity_gross":                                               "V3_AMOUNT_REQUIRED",
	"V3State|ticks[0].liquidity_net_i128_be":                                         "V3_LIQUIDITY_NET_WIDTH",
	"V3State|fee_protocol":                                                           "ACCEPT",
	"V3State|factory_code_sha256":                                                    "ACCEPT",
	"V3State|implementation":                                                         "ACCEPT",
	"V3State|implementation_code_sha256":                                             "ACCEPT",
	"V3State|swap_fees":                                                              "ACCEPT",
	"V3State|swap_fees.fee_growth_global0_x128":                                      "V3_AMOUNT_REQUIRED",
	"V3State|swap_fees.fee_growth_global1_x128":                                      "V3_AMOUNT_REQUIRED",
	"V3State|swap_fees.protocol_fees0":                                               "V3_AMOUNT_REQUIRED",
	"V3State|swap_fees.protocol_fees1":                                               "V3_AMOUNT_REQUIRED",
	"V3State|swap_fees.ticks":                                                        "V3_SWAP_FEE_TICKS",
	"V3State|swap_fees.ticks[0].tick":                                                "V3_SWAP_FEE_TICKS",
	"V3State|swap_fees.ticks[0].fee_growth_outside0_x128":                            "V3_AMOUNT_REQUIRED",
	"V3State|swap_fees.ticks[0].fee_growth_outside1_x128":                            "V3_AMOUNT_REQUIRED",
	"V3State|oracle":                                                                 "ACCEPT",
	"V3State|oracle.bank_unix_timestamp":                                             "V3_ORACLE_BANK_TIMESTAMP",
	"V3State|oracle.observation_index":                                               "ACCEPT",
	"V3State|oracle.observation_cardinality":                                         "V3_ORACLE_CARDINALITY",
	"V3State|oracle.observation_cardinality_next":                                    "V3_ORACLE_CARDINALITY",
	"V3State|oracle.latest_observation":                                              "V3_ORACLE_OBSERVATION_REQUIRED",
	"V3State|oracle.latest_observation.block_timestamp":                              "ACCEPT",
	"V3State|oracle.latest_observation.tick_cumulative":                              "V3_ORACLE_SIGNED_WIDTH",
	"V3State|oracle.latest_observation.seconds_per_liquidity_cumulative_x128":        "V3_AMOUNT_REQUIRED",
	"V3State|oracle.ticks":                                                           "V3_ORACLE_TICKS",
	"V3State|oracle.ticks[0].tick":                                                   "V3_ORACLE_TICKS",
	"V3State|oracle.ticks[0].tick_cumulative_outside":                                "V3_ORACLE_SIGNED_WIDTH",
	"V3State|oracle.ticks[0].seconds_per_liquidity_outside_x128":                     "V3_AMOUNT_REQUIRED",
	"V3State|oracle.ticks[0].seconds_outside":                                        "ACCEPT",
	"SingletonCLState|manager":                                                       "SINGLETON_WIRE_IDENTITY",
	"SingletonCLState|manager_code_sha256":                                           "SINGLETON_WIRE_REQUIRED",
	"SingletonCLState|pool_id":                                                       "SINGLETON_WIRE_REQUIRED",
	"SingletonCLState|lp_fee":                                                        "ACCEPT",
	"SingletonCLState|protocol_fee0":                                                 "ACCEPT",
	"SingletonCLState|protocol_fee1":                                                 "ACCEPT",
	"SingletonCLState|hooks":                                                         "SINGLETON_WIRE_IDENTITY",
	"SingletonCLState|parameters":                                                    "ACCEPT",
	"SingletonCLState|core":                                                          "SINGLETON_WIRE_REQUIRED",
	"SingletonCLState|core.sqrt_price_x96":                                           "SINGLETON_AMOUNT_REQUIRED",
	"SingletonCLState|core.tick":                                                     "SINGLETON_PRICE_TICK_MISMATCH",
	"SingletonCLState|core.liquidity":                                                "SINGLETON_AMOUNT_REQUIRED",
	"SingletonCLState|core.tick_spacing":                                             "SINGLETON_STATE_LIMIT",
	"SingletonCLState|core.max_steps":                                                "SINGLETON_STATE_LIMIT",
	"SingletonCLState|core.tick_words":                                               "SINGLETON_STATE_LIMIT",
	"SingletonCLState|core.tick_words[0].word_pos":                                   "SINGLETON_BITMAP_SEQUENCE",
	"SingletonCLState|core.tick_words[0].bitmap":                                     "SINGLETON_AMOUNT_REQUIRED",
	"SingletonCLState|core.ticks":                                                    "SINGLETON_INCOMPLETE_TICKS",
	"SingletonCLState|core.ticks[0].tick":                                            "SINGLETON_INCOMPLETE_TICKS",
	"SingletonCLState|core.ticks[0].liquidity_gross":                                 "SINGLETON_AMOUNT_REQUIRED",
	"SingletonCLState|core.ticks[0].liquidity_net_i128_be":                           "SINGLETON_NET_WIDTH",
	"SingletonAdvancedState|protocol":                                                "SINGLETON_PROTOCOL_UNSUPPORTED",
	"SingletonAdvancedState|currency0":                                               "SINGLETON_ADDRESS",
	"SingletonAdvancedState|currency1":                                               "SINGLETON_ADDRESS",
	"SingletonAdvancedState|key_fee":                                                 "SINGLETON_POOL_ID",
	"SingletonAdvancedState|snapshot_block_hash":                                     "SINGLETON_ADVANCED_WIRE_REQUIRED",
	"SingletonAdvancedState|snapshot":                                                "SINGLETON_ADVANCED_WIRE_REQUIRED",
	"SingletonAdvancedState|snapshot.manager":                                        "SINGLETON_MANAGER_IDENTITY",
	"SingletonAdvancedState|snapshot.manager_code_sha256":                            "SINGLETON_WIRE_REQUIRED",
	"SingletonAdvancedState|snapshot.pool_id":                                        "SINGLETON_WIRE_REQUIRED",
	"SingletonAdvancedState|snapshot.lp_fee":                                         "SINGLETON_LP_FEE_MISMATCH",
	"SingletonAdvancedState|snapshot.protocol_fee0":                                  "ACCEPT",
	"SingletonAdvancedState|snapshot.protocol_fee1":                                  "ACCEPT",
	"SingletonAdvancedState|snapshot.hooks":                                          "SINGLETON_ADDRESS",
	"SingletonAdvancedState|snapshot.parameters":                                     "SINGLETON_DIGEST",
	"SingletonAdvancedState|snapshot.core":                                           "SINGLETON_WIRE_REQUIRED",
	"SingletonAdvancedState|snapshot.core.sqrt_price_x96":                            "SINGLETON_AMOUNT_REQUIRED",
	"SingletonAdvancedState|snapshot.core.tick":                                      "SINGLETON_PRICE_TICK_MISMATCH",
	"SingletonAdvancedState|snapshot.core.liquidity":                                 "SINGLETON_AMOUNT_REQUIRED",
	"SingletonAdvancedState|snapshot.core.tick_spacing":                              "SINGLETON_ADVANCED_KEY",
	"SingletonAdvancedState|snapshot.core.max_steps":                                 "SINGLETON_STATE_LIMIT",
	"SingletonAdvancedState|snapshot.core.tick_words":                                "SINGLETON_STATE_LIMIT",
	"SingletonAdvancedState|snapshot.core.tick_words[0].word_pos":                    "SINGLETON_CURRENT_TICK_UNPROVEN",
	"SingletonAdvancedState|snapshot.core.tick_words[0].bitmap":                      "SINGLETON_AMOUNT_REQUIRED",
	"SingletonAdvancedState|snapshot.core.ticks":                                     "SINGLETON_INCOMPLETE_TICKS",
	"SingletonAdvancedState|snapshot.core.ticks[0].tick":                             "SINGLETON_INCOMPLETE_TICKS",
	"SingletonAdvancedState|snapshot.core.ticks[0].liquidity_gross":                  "SINGLETON_AMOUNT_REQUIRED",
	"SingletonAdvancedState|snapshot.core.ticks[0].liquidity_net_i128_be":            "SINGLETON_NET_WIDTH",
	"SingletonAdvancedState|hook_model":                                              "ACCEPT",
	"InfinityBinState|manager":                                                       "INFINITY_BIN_IDENTITY",
	"InfinityBinState|manager_code_sha256":                                           "INFINITY_BIN_WIRE_DIGEST_WIDTH",
	"InfinityBinState|vault":                                                         "INFINITY_BIN_IDENTITY",
	"InfinityBinState|vault_code_sha256":                                             "INFINITY_BIN_WIRE_DIGEST_WIDTH",
	"InfinityBinState|pool_id":                                                       "INFINITY_BIN_WIRE_DIGEST_WIDTH",
	"InfinityBinState|hooks":                                                         "INFINITY_BIN_IDENTITY",
	"InfinityBinState|parameters":                                                    "INFINITY_BIN_WIRE_DIGEST_WIDTH",
	"InfinityBinState|token0_code_sha256":                                            "ACCEPT",
	"InfinityBinState|token1_code_sha256":                                            "INFINITY_BIN_WIRE_DIGEST_WIDTH",
	"InfinityBinState|bin_step":                                                      "INFINITY_BIN_STATE_LIMIT",
	"InfinityBinState|active_id":                                                     "INFINITY_BIN_DETACHED_ACTIVE",
	"InfinityBinState|lp_fee":                                                        "ACCEPT",
	"InfinityBinState|protocol_fee0":                                                 "ACCEPT",
	"InfinityBinState|protocol_fee1":                                                 "ACCEPT",
	"InfinityBinState|max_bins":                                                      "INFINITY_BIN_STATE_LIMIT",
	"InfinityBinState|max_tree_words":                                                "INFINITY_BIN_STATE_LIMIT",
	"InfinityBinState|max_steps":                                                     "INFINITY_BIN_STATE_LIMIT",
	"InfinityBinState|tree_level0":                                                   "INFINITY_BIN_WIRE_AMOUNT_REQUIRED",
	"InfinityBinState|tree_level1":                                                   "INFINITY_BIN_TREE_INCOMPLETE",
	"InfinityBinState|tree_level1[0].index":                                          "INFINITY_BIN_TREE_WORD",
	"InfinityBinState|tree_level1[0].value":                                          "INFINITY_BIN_WIRE_AMOUNT_REQUIRED",
	"InfinityBinState|tree_level2":                                                   "INFINITY_BIN_TREE_INCOMPLETE",
	"InfinityBinState|tree_level2[0].index":                                          "INFINITY_BIN_TREE_WORD",
	"InfinityBinState|tree_level2[0].value":                                          "INFINITY_BIN_WIRE_AMOUNT_REQUIRED",
	"InfinityBinState|bins":                                                          "INFINITY_BIN_TREE_ROOT",
	"InfinityBinState|bins[0].id":                                                    "INFINITY_BIN_ID_SEQUENCE",
	"InfinityBinState|bins[0].reserve0":                                              "INFINITY_BIN_WIRE_AMOUNT_REQUIRED",
	"InfinityBinState|bins[0].reserve1":                                              "INFINITY_BIN_WIRE_AMOUNT_REQUIRED",
	"InfinityBinState|bins[0].total_shares":                                          "INFINITY_BIN_WIRE_AMOUNT_REQUIRED",
	"InfinityBinState|app_reserve0":                                                  "INFINITY_BIN_WIRE_AMOUNT_REQUIRED",
	"InfinityBinState|app_reserve1":                                                  "INFINITY_BIN_WIRE_AMOUNT_REQUIRED",
	"InfinityBinState|protocol_fees0":                                                "INFINITY_BIN_WIRE_AMOUNT_REQUIRED",
	"InfinityBinState|protocol_fees1":                                                "INFINITY_BIN_WIRE_AMOUNT_REQUIRED",
	"InfinityBinState|block_number":                                                  "ACCEPT",
	"InfinityBinState|timestamp":                                                     "INFINITY_BIN_SOURCE_BANK",
	"InfinityBinState|block_hash":                                                    "INFINITY_BIN_WIRE_DIGEST_WIDTH",
	"InfinityBinState|detached_active":                                               "ACCEPT",
	"InfinityBinState|detached_active.id":                                            "INFINITY_BIN_DETACHED_ACTIVE",
	"InfinityBinState|detached_active.reserve0":                                      "INFINITY_BIN_WIRE_AMOUNT_REQUIRED",
	"InfinityBinState|detached_active.reserve1":                                      "INFINITY_BIN_WIRE_AMOUNT_REQUIRED",
	"InfinityBinState|detached_active.total_shares":                                  "INFINITY_BIN_WIRE_AMOUNT_REQUIRED",
	"InfinityBinState|hook_model":                                                    "ACCEPT",
	"LfjState|code_sha256":                                                           "LFJ_WIRE_DIGEST_WIDTH",
	"LfjState|implementation":                                                        "LFJ_STATE_IDENTITY",
	"LfjState|implementation_code_sha256":                                            "LFJ_WIRE_DIGEST_WIDTH",
	"LfjState|factory":                                                               "LFJ_STATE_IDENTITY",
	"LfjState|factory_code_sha256":                                                   "LFJ_WIRE_DIGEST_WIDTH",
	"LfjState|token0_code_sha256":                                                    "LFJ_WIRE_DIGEST_WIDTH",
	"LfjState|token1_code_sha256":                                                    "LFJ_WIRE_DIGEST_WIDTH",
	"LfjState|block_hash":                                                            "LFJ_WIRE_DIGEST_WIDTH",
	"LfjState|block_number":                                                          "LFJ_WIRE_BANK_REQUIRED",
	"LfjState|timestamp":                                                             "LFJ_WIRE_BANK_REQUIRED",
	"LfjState|bin_step":                                                              "LFJ_STATE_IDENTITY",
	"LfjState|parameters":                                                            "LFJ_WIRE_AMOUNT_REQUIRED",
	"LfjState|raw_reserve0":                                                          "LFJ_WIRE_AMOUNT_REQUIRED",
	"LfjState|raw_reserve1":                                                          "LFJ_WIRE_AMOUNT_REQUIRED",
	"LfjState|protocol_fees0":                                                        "LFJ_WIRE_AMOUNT_REQUIRED",
	"LfjState|protocol_fees1":                                                        "LFJ_WIRE_AMOUNT_REQUIRED",
	"LfjState|bins":                                                                  "LFJ_RESERVE_ACCOUNTING",
	"LfjState|bins[0].id":                                                            "LFJ_BIN_SET",
	"LfjState|bins[0].reserve0":                                                      "LFJ_WIRE_AMOUNT_REQUIRED",
	"LfjState|bins[0].reserve1":                                                      "LFJ_WIRE_AMOUNT_REQUIRED",
	"LfjState|bins[0].total_shares":                                                  "LFJ_WIRE_AMOUNT_REQUIRED",
	"LfjState|oracle_samples":                                                        "LFJ_ORACLE_MISSING",
	"LfjState|oracle_samples[0].index":                                               "LFJ_ORACLE_SET",
	"LfjState|oracle_samples[0].data":                                                "LFJ_WIRE_AMOUNT_REQUIRED",
	"LfjState|max_bins":                                                              "LFJ_STATE_IDENTITY",
	"LfjState|max_steps":                                                             "LFJ_STATE_IDENTITY",
	"SlipstreamState|core":                                                           "SLIPSTREAM_WIRE_CORE_REQUIRED",
	"SlipstreamState|core.sqrt_price_x96":                                            "V3_AMOUNT_REQUIRED",
	"SlipstreamState|core.tick":                                                      "V3_PRICE_TICK_MISMATCH",
	"SlipstreamState|core.liquidity":                                                 "V3_AMOUNT_REQUIRED",
	"SlipstreamState|core.tick_spacing":                                              "V3_STATE_LIMIT",
	"SlipstreamState|core.factory":                                                   "POOL_FACTORY_IDENTITY",
	"SlipstreamState|core.code_sha256":                                               "V3_CODE_IDENTITY",
	"SlipstreamState|core.max_steps":                                                 "V3_STATE_LIMIT",
	"SlipstreamState|core.tick_words":                                                "V3_STATE_LIMIT",
	"SlipstreamState|core.tick_words[0].word_pos":                                    "V3_BITMAP_SEQUENCE",
	"SlipstreamState|core.tick_words[0].bitmap":                                      "V3_AMOUNT_REQUIRED",
	"SlipstreamState|core.ticks":                                                     "V3_INCOMPLETE_TICKS",
	"SlipstreamState|core.ticks[0].tick":                                             "V3_INCOMPLETE_TICKS",
	"SlipstreamState|core.ticks[0].liquidity_gross":                                  "V3_AMOUNT_REQUIRED",
	"SlipstreamState|core.ticks[0].liquidity_net_i128_be":                            "V3_LIQUIDITY_NET_WIDTH",
	"SlipstreamState|core.fee_protocol":                                              "ACCEPT",
	"SlipstreamState|core.factory_code_sha256":                                       "SLIPSTREAM_CONTEXT_DIGEST",
	"SlipstreamState|core.implementation":                                            "V3_IMPLEMENTATION_IDENTITY",
	"SlipstreamState|core.implementation_code_sha256":                                "POOL_CODE_IDENTITY",
	"SlipstreamState|core.swap_fees":                                                 "ACCEPT",
	"SlipstreamState|core.oracle":                                                    "ACCEPT",
	"SlipstreamState|implementation_template_sha256":                                 "SLIPSTREAM_CONTEXT_CODE_OR_LOCK",
	"SlipstreamState|factory_template_sha256":                                        "SLIPSTREAM_CONTEXT_CODE_OR_LOCK",
	"SlipstreamState|token0_code_sha256":                                             "SLIPSTREAM_CONTEXT_DIGEST",
	"SlipstreamState|token1_code_sha256":                                             "SLIPSTREAM_CONTEXT_DIGEST",
	"SlipstreamState|factory_voter":                                                  "POOL_ADDRESS_NOT_CANONICAL",
	"SlipstreamState|voter_code_sha256":                                              "SLIPSTREAM_CONTEXT_CODE_OR_LOCK",
	"SlipstreamState|voter_gauge":                                                    "POOL_ADDRESS_NOT_CANONICAL",
	"SlipstreamState|voter_gauge_alive":                                              "SLIPSTREAM_WIRE_VOTER_GAUGE_ALIVE_REQUIRED",
	"SlipstreamState|factory_default_fee":                                            "SLIPSTREAM_WIRE_FACTORY_DEFAULT_FEE_REQUIRED",
	"SlipstreamState|factory_default_unstaked_fee":                                   "SLIPSTREAM_WIRE_FACTORY_DEFAULT_UNSTAKED_FEE_REQUIRED",
	"SlipstreamState|factory_registered":                                             "SLIPSTREAM_WIRE_FACTORY_REGISTERED_REQUIRED",
	"SlipstreamState|swap_fee_module":                                                "SLIPSTREAM_WIRE_SWAP_FEE_MODULE_REQUIRED",
	"SlipstreamState|swap_fee_module.kind":                                           "SLIPSTREAM_UNKNOWN_MODULE",
	"SlipstreamState|swap_fee_module.address":                                        "POOL_ADDRESS_NOT_CANONICAL",
	"SlipstreamState|swap_fee_module.code_sha256":                                    "SLIPSTREAM_MODULE_CODE",
	"SlipstreamState|swap_fee_module.template_sha256":                                "SLIPSTREAM_MODULE_CODE",
	"SlipstreamState|swap_fee_module.factory":                                        "POOL_ADDRESS_NOT_CANONICAL",
	"SlipstreamState|swap_fee_module.custom_fee":                                     "SLIPSTREAM_WIRE_CUSTOM_FEE_REQUIRED",
	"SlipstreamState|swap_fee_module.dynamic":                                        "SLIPSTREAM_DYNAMIC_FEE_PARAMETERS",
	"SlipstreamState|swap_fee_module.dynamic.base_fee":                               "SLIPSTREAM_WIRE_BASE_FEE_REQUIRED",
	"SlipstreamState|swap_fee_module.dynamic.fee_cap":                                "SLIPSTREAM_WIRE_FEE_CAP_REQUIRED",
	"SlipstreamState|swap_fee_module.dynamic.scaling_factor":                         "SLIPSTREAM_WIRE_SCALING_FACTOR_REQUIRED",
	"SlipstreamState|swap_fee_module.dynamic.initial_fee_enabled":                    "SLIPSTREAM_WIRE_INITIAL_FEE_ENABLED_REQUIRED",
	"SlipstreamState|swap_fee_module.dynamic.initial_fee":                            "SLIPSTREAM_WIRE_INITIAL_FEE_REQUIRED",
	"SlipstreamState|swap_fee_module.dynamic.default_scaling_factor":                 "SLIPSTREAM_WIRE_DEFAULT_SCALING_FACTOR_REQUIRED",
	"SlipstreamState|swap_fee_module.dynamic.default_fee_cap":                        "SLIPSTREAM_WIRE_DEFAULT_FEE_CAP_REQUIRED",
	"SlipstreamState|swap_fee_module.dynamic.seconds_ago":                            "SLIPSTREAM_WIRE_SECONDS_AGO_REQUIRED",
	"SlipstreamState|unstaked_fee_module":                                            "SLIPSTREAM_WIRE_UNSTAKED_FEE_MODULE_REQUIRED",
	"SlipstreamState|unstaked_fee_module.kind":                                       "SLIPSTREAM_UNKNOWN_MODULE",
	"SlipstreamState|unstaked_fee_module.address":                                    "POOL_ADDRESS_NOT_CANONICAL",
	"SlipstreamState|unstaked_fee_module.code_sha256":                                "ACCEPT",
	"SlipstreamState|unstaked_fee_module.template_sha256":                            "ACCEPT",
	"SlipstreamState|unstaked_fee_module.factory":                                    "POOL_ADDRESS_NOT_CANONICAL",
	"SlipstreamState|unstaked_fee_module.custom_fee":                                 "SLIPSTREAM_WIRE_CUSTOM_FEE_REQUIRED",
	"SlipstreamState|unstaked_fee_module.dynamic":                                    "ACCEPT",
	"SlipstreamState|origins":                                                        "SLIPSTREAM_ORIGIN_SCOPE",
	"SlipstreamState|origins[0].origin":                                              "SLIPSTREAM_ORIGIN_VALUES",
	"SlipstreamState|origins[0].discount":                                            "SLIPSTREAM_WIRE_DISCOUNT_REQUIRED",
	"SlipstreamState|origins[0].view_swap_fee":                                       "SLIPSTREAM_WIRE_VIEW_SWAP_FEE_REQUIRED",
	"SlipstreamState|origins[0].view_unstaked_fee":                                   "SLIPSTREAM_WIRE_VIEW_UNSTAKED_FEE_REQUIRED",
	"SlipstreamState|view_origin":                                                    "POOL_ADDRESS_NOT_CANONICAL",
	"SlipstreamState|view_swap_fee":                                                  "SLIPSTREAM_WIRE_VIEW_SWAP_FEE_REQUIRED",
	"SlipstreamState|view_unstaked_fee":                                              "SLIPSTREAM_WIRE_VIEW_UNSTAKED_FEE_REQUIRED",
	"SlipstreamState|raw_balance0":                                                   "SLIPSTREAM_WIRE_AMOUNT_REQUIRED",
	"SlipstreamState|raw_balance1":                                                   "SLIPSTREAM_WIRE_AMOUNT_REQUIRED",
	"SlipstreamState|fee_growth_global0":                                             "SLIPSTREAM_WIRE_AMOUNT_REQUIRED",
	"SlipstreamState|fee_growth_global1":                                             "SLIPSTREAM_WIRE_AMOUNT_REQUIRED",
	"SlipstreamState|reward_growth_global":                                           "SLIPSTREAM_WIRE_AMOUNT_REQUIRED",
	"SlipstreamState|gauge_fees0":                                                    "SLIPSTREAM_WIRE_AMOUNT_REQUIRED",
	"SlipstreamState|gauge_fees1":                                                    "SLIPSTREAM_WIRE_AMOUNT_REQUIRED",
	"SlipstreamState|reward_rate":                                                    "SLIPSTREAM_WIRE_AMOUNT_REQUIRED",
	"SlipstreamState|reward_reserve":                                                 "SLIPSTREAM_WIRE_AMOUNT_REQUIRED",
	"SlipstreamState|period_finish":                                                  "SLIPSTREAM_WIRE_AMOUNT_REQUIRED",
	"SlipstreamState|rollover":                                                       "SLIPSTREAM_WIRE_AMOUNT_REQUIRED",
	"SlipstreamState|staked_liquidity":                                               "SLIPSTREAM_WIRE_AMOUNT_REQUIRED",
	"SlipstreamState|last_updated":                                                   "SLIPSTREAM_WIRE_LAST_UPDATED_REQUIRED",
	"SlipstreamState|max_liquidity_per_tick":                                         "SLIPSTREAM_WIRE_AMOUNT_REQUIRED",
	"SlipstreamState|gauge":                                                          "POOL_ADDRESS_NOT_CANONICAL",
	"SlipstreamState|nft":                                                            "POOL_ADDRESS_NOT_CANONICAL",
	"SlipstreamState|factory_registry":                                               "POOL_ADDRESS_NOT_CANONICAL",
	"SlipstreamState|observation_index":                                              "SLIPSTREAM_WIRE_OBSERVATION_INDEX_REQUIRED",
	"SlipstreamState|observation_cardinality":                                        "SLIPSTREAM_WIRE_OBSERVATION_CARDINALITY_REQUIRED",
	"SlipstreamState|observation_cardinality_next":                                   "SLIPSTREAM_WIRE_OBSERVATION_CARDINALITY_NEXT_REQUIRED",
	"SlipstreamState|unlocked":                                                       "SLIPSTREAM_WIRE_UNLOCKED_REQUIRED",
	"SlipstreamState|ticks":                                                          "SLIPSTREAM_FULL_TICK_SET",
	"SlipstreamState|ticks[0].tick":                                                  "SLIPSTREAM_WIRE_TICK_REQUIRED",
	"SlipstreamState|ticks[0].liquidity_gross":                                       "SLIPSTREAM_WIRE_AMOUNT_REQUIRED",
	"SlipstreamState|ticks[0].liquidity_net":                                         "SLIPSTREAM_WIRE_SIGNED_WIDTH",
	"SlipstreamState|ticks[0].staked_liquidity_net":                                  "SLIPSTREAM_WIRE_SIGNED_WIDTH",
	"SlipstreamState|ticks[0].fee_growth_outside0":                                   "SLIPSTREAM_WIRE_AMOUNT_REQUIRED",
	"SlipstreamState|ticks[0].fee_growth_outside1":                                   "SLIPSTREAM_WIRE_AMOUNT_REQUIRED",
	"SlipstreamState|ticks[0].reward_growth_outside":                                 "SLIPSTREAM_WIRE_AMOUNT_REQUIRED",
	"SlipstreamState|ticks[0].tick_cumulative_outside":                               "SLIPSTREAM_WIRE_SIGNED_WIDTH",
	"SlipstreamState|ticks[0].seconds_per_liquidity_outside_x128":                    "SLIPSTREAM_WIRE_AMOUNT_REQUIRED",
	"SlipstreamState|ticks[0].seconds_outside":                                       "SLIPSTREAM_WIRE_SECONDS_OUTSIDE_REQUIRED",
	"SlipstreamState|ticks[0].initialized":                                           "SLIPSTREAM_WIRE_INITIALIZED_REQUIRED",
	"SlipstreamState|observations":                                                   "SLIPSTREAM_OBSERVATION_SCOPE",
	"SlipstreamState|observations[0].block_timestamp":                                "SLIPSTREAM_WIRE_BLOCK_TIMESTAMP_REQUIRED",
	"SlipstreamState|observations[0].tick_cumulative":                                "SLIPSTREAM_WIRE_SIGNED_WIDTH",
	"SlipstreamState|observations[0].seconds_per_liquidity_cumulative_x128":          "SLIPSTREAM_WIRE_AMOUNT_REQUIRED",
	"SlipstreamState|observations[0].initialized":                                    "SLIPSTREAM_WIRE_INITIALIZED_REQUIRED",
	"SlipstreamState|block_hash":                                                     "SLIPSTREAM_CONTEXT_BANK",
	"SlipstreamState|block_number":                                                   "SLIPSTREAM_WIRE_BLOCK_NUMBER_REQUIRED",
	"SlipstreamState|timestamp":                                                      "SLIPSTREAM_WIRE_TIMESTAMP_REQUIRED",
	"SlipstreamState|max_observations":                                               "SLIPSTREAM_WIRE_MAX_OBSERVATIONS_REQUIRED",
	"SlipstreamState|derived":                                                        "SLIPSTREAM_WIRE_DERIVED_REQUIRED",
	"PancakeBscLmState|ledger":                                                       "BSC4_LEDGER_REQUIRED",
	"PancakeBscLmState|ledger.core":                                                  "PANCAKE_LM_WIRE_CORE_REQUIRED",
	"PancakeBscLmState|ledger.core.sqrt_price_x96":                                   "V3_AMOUNT_REQUIRED",
	"PancakeBscLmState|ledger.core.tick":                                             "V3_PRICE_TICK_MISMATCH",
	"PancakeBscLmState|ledger.core.liquidity":                                        "V3_AMOUNT_REQUIRED",
	"PancakeBscLmState|ledger.core.tick_spacing":                                     "V3_STATE_LIMIT",
	"PancakeBscLmState|ledger.core.factory":                                          "POOL_FACTORY_IDENTITY",
	"PancakeBscLmState|ledger.core.code_sha256":                                      "V3_CODE_IDENTITY",
	"PancakeBscLmState|ledger.core.max_steps":                                        "V3_STATE_LIMIT",
	"PancakeBscLmState|ledger.core.tick_words":                                       "V3_STATE_LIMIT",
	"PancakeBscLmState|ledger.core.tick_words[0].word_pos":                           "V3_BITMAP_SEQUENCE",
	"PancakeBscLmState|ledger.core.tick_words[0].bitmap":                             "V3_AMOUNT_REQUIRED",
	"PancakeBscLmState|ledger.core.ticks":                                            "V3_INCOMPLETE_TICKS",
	"PancakeBscLmState|ledger.core.ticks[0].tick":                                    "V3_INCOMPLETE_TICKS",
	"PancakeBscLmState|ledger.core.ticks[0].liquidity_gross":                         "V3_AMOUNT_REQUIRED",
	"PancakeBscLmState|ledger.core.ticks[0].liquidity_net_i128_be":                   "V3_LIQUIDITY_NET_WIDTH",
	"PancakeBscLmState|ledger.core.fee_protocol":                                     "PANCAKE_LM_CORE_OBSERVATION_BINDING",
	"PancakeBscLmState|ledger.core.factory_code_sha256":                              "PANCAKE_LM_CODE_DIGEST",
	"PancakeBscLmState|ledger.core.implementation":                                   "ACCEPT",
	"PancakeBscLmState|ledger.core.implementation_code_sha256":                       "ACCEPT",
	"PancakeBscLmState|ledger.core.swap_fees":                                        "ACCEPT",
	"PancakeBscLmState|ledger.core.oracle":                                           "ACCEPT",
	"PancakeBscLmState|ledger.tick":                                                  "PANCAKE_LM_WIRE_TICK_REQUIRED",
	"PancakeBscLmState|ledger.fee_protocol":                                          "PANCAKE_LM_WIRE_FEE_PROTOCOL_REQUIRED",
	"PancakeBscLmState|ledger.pool_template_sha256":                                  "BSC4_CODE_TEMPLATE",
	"PancakeBscLmState|ledger.factory_template_sha256":                               "BSC4_CODE_TEMPLATE",
	"PancakeBscLmState|ledger.token0_code_sha256":                                    "PANCAKE_LM_CODE_DIGEST",
	"PancakeBscLmState|ledger.token1_code_sha256":                                    "PANCAKE_LM_CODE_DIGEST",
	"PancakeBscLmState|ledger.factory_registered":                                    "PANCAKE_LM_WIRE_FACTORY_REGISTERED_REQUIRED",
	"PancakeBscLmState|ledger.master_chef":                                           "BSC4_LEDGER_REQUIRED",
	"PancakeBscLmState|ledger.master_chef.address":                                   "PANCAKE_LM_IDENTITY",
	"PancakeBscLmState|ledger.master_chef.code_sha256":                               "PANCAKE_LM_MASTER_CHEF_IDENTITY",
	"PancakeBscLmState|ledger.master_chef.template_sha256":                           "BSC4_CODE_TEMPLATE",
	"PancakeBscLmState|ledger.master_chef.cake":                                      "PANCAKE_LM_IDENTITY",
	"PancakeBscLmState|ledger.master_chef.weth":                                      "PANCAKE_LM_IDENTITY",
	"PancakeBscLmState|ledger.master_chef.position_manager":                          "PANCAKE_LM_IDENTITY",
	"PancakeBscLmState|ledger.master_chef.pool_pid":                                  "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeBscLmState|ledger.master_chef.pool_address":                              "PANCAKE_LM_IDENTITY",
	"PancakeBscLmState|ledger.master_chef.pool_token0":                               "PANCAKE_LM_IDENTITY",
	"PancakeBscLmState|ledger.master_chef.pool_token1":                               "PANCAKE_LM_IDENTITY",
	"PancakeBscLmState|ledger.master_chef.pool_fee":                                  "PANCAKE_LM_WIRE_POOL_FEE_REQUIRED",
	"PancakeBscLmState|ledger.master_chef.pool_alloc_point":                          "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeBscLmState|ledger.master_chef.total_alloc_point":                         "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeBscLmState|ledger.master_chef.latest_period_cake_per_second":             "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeBscLmState|ledger.master_chef.latest_period_end_time":                    "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeBscLmState|ledger.master_chef.view_reward_per_second":                    "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeBscLmState|ledger.master_chef.view_end_time":                             "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeBscLmState|ledger.lm":                                                    "BSC4_LEDGER_REQUIRED",
	"PancakeBscLmState|ledger.lm.address":                                            "PANCAKE_LM_IDENTITY",
	"PancakeBscLmState|ledger.lm.code_sha256":                                        "PANCAKE_LM_IMPLEMENTATION",
	"PancakeBscLmState|ledger.lm.template_sha256":                                    "BSC4_CODE_TEMPLATE",
	"PancakeBscLmState|ledger.lm.pool":                                               "PANCAKE_LM_IDENTITY",
	"PancakeBscLmState|ledger.lm.master_chef":                                        "PANCAKE_LM_IDENTITY",
	"PancakeBscLmState|ledger.lm.reward_growth_global":                               "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeBscLmState|ledger.lm.liquidity":                                          "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeBscLmState|ledger.lm.last_reward_timestamp":                              "PANCAKE_LM_WIRE_LAST_REWARD_TIMESTAMP_REQUIRED",
	"PancakeBscLmState|ledger.lm.ticks":                                              "BSC4_MIGRATION_SCOPE",
	"PancakeBscLmState|ledger.lm.ticks[0].tick":                                      "PANCAKE_LM_WIRE_TICK_REQUIRED",
	"PancakeBscLmState|ledger.lm.ticks[0].liquidity_gross":                           "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeBscLmState|ledger.lm.ticks[0].liquidity_net":                             "PANCAKE_LM_WIRE_SIGNED_WIDTH",
	"PancakeBscLmState|ledger.lm.ticks[0].reward_growth_outside":                     "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeBscLmState|ledger.raw_balance0":                                          "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeBscLmState|ledger.raw_balance1":                                          "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeBscLmState|ledger.fee_growth_global0":                                    "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeBscLmState|ledger.fee_growth_global1":                                    "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeBscLmState|ledger.protocol_fees0":                                        "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeBscLmState|ledger.protocol_fees1":                                        "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeBscLmState|ledger.max_liquidity_per_tick":                                "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeBscLmState|ledger.observation_index":                                     "PANCAKE_LM_WIRE_OBSERVATION_INDEX_REQUIRED",
	"PancakeBscLmState|ledger.observation_cardinality":                               "PANCAKE_LM_WIRE_OBSERVATION_CARDINALITY_REQUIRED",
	"PancakeBscLmState|ledger.observation_cardinality_next":                          "PANCAKE_LM_WIRE_OBSERVATION_CARDINALITY_NEXT_REQUIRED",
	"PancakeBscLmState|ledger.unlocked":                                              "PANCAKE_LM_WIRE_UNLOCKED_REQUIRED",
	"PancakeBscLmState|ledger.ticks":                                                 "PANCAKE_LM_COMPLETE_TICK_SCOPE",
	"PancakeBscLmState|ledger.ticks[0].tick":                                         "PANCAKE_LM_WIRE_TICK_REQUIRED",
	"PancakeBscLmState|ledger.ticks[0].liquidity_gross":                              "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeBscLmState|ledger.ticks[0].liquidity_net":                                "PANCAKE_LM_WIRE_SIGNED_WIDTH",
	"PancakeBscLmState|ledger.ticks[0].fee_growth_outside0":                          "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeBscLmState|ledger.ticks[0].fee_growth_outside1":                          "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeBscLmState|ledger.ticks[0].tick_cumulative_outside":                      "PANCAKE_LM_WIRE_SIGNED_WIDTH",
	"PancakeBscLmState|ledger.ticks[0].seconds_per_liquidity_outside_x128":           "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeBscLmState|ledger.ticks[0].seconds_outside":                              "PANCAKE_LM_WIRE_SECONDS_OUTSIDE_REQUIRED",
	"PancakeBscLmState|ledger.ticks[0].initialized":                                  "PANCAKE_LM_WIRE_INITIALIZED_REQUIRED",
	"PancakeBscLmState|ledger.observations":                                          "PANCAKE_LM_OBSERVATION_SCOPE",
	"PancakeBscLmState|ledger.observations[0].block_timestamp":                       "PANCAKE_LM_WIRE_BLOCK_TIMESTAMP_REQUIRED",
	"PancakeBscLmState|ledger.observations[0].tick_cumulative":                       "PANCAKE_LM_WIRE_SIGNED_WIDTH",
	"PancakeBscLmState|ledger.observations[0].seconds_per_liquidity_cumulative_x128": "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeBscLmState|ledger.observations[0].initialized":                           "PANCAKE_LM_WIRE_INITIALIZED_REQUIRED",
	"PancakeBscLmState|ledger.block_hash":                                            "PANCAKE_LM_BANK",
	"PancakeBscLmState|ledger.block_number":                                          "PANCAKE_LM_WIRE_BLOCK_NUMBER_REQUIRED",
	"PancakeBscLmState|ledger.timestamp":                                             "PANCAKE_LM_WIRE_TIMESTAMP_REQUIRED",
	"PancakeBscLmState|ledger.max_observations":                                      "PANCAKE_LM_WIRE_MAX_OBSERVATIONS_REQUIRED",
	"PancakeBscLmState|ledger.derived":                                               "PANCAKE_LM_WIRE_DERIVED_REQUIRED",
	"PancakeBscLmState|initialization":                                               "BSC4_LEDGER_REQUIRED",
	"PancakeBscLmState|flags":                                                        "BSC4_MIGRATION_SCOPE",
	"PancakeBscLmState|flags[0].tick":                                                "BSC4_FLAG_REQUIRED",
	"PancakeBscLmState|flags[0].migrated":                                            "BSC4_FLAG_REQUIRED",
	"PancakeBscLmState|predecessors":                                                 "BSC4_MIGRATION_SCOPE",
	"PancakeBscLmState|predecessors[0].address":                                      "BSC4_PREDECESSOR_IDENTITY",
	"PancakeBscLmState|predecessors[0].code_sha256":                                  "BSC4_PREDECESSOR_REQUIRED",
	"PancakeBscLmState|predecessors[0].template_sha256":                              "BSC4_PREDECESSOR_REQUIRED",
	"PancakeBscLmState|predecessors[0].ticks":                                        "BSC4_PREDECESSOR_TICK_SCOPE",
	"PancakeBscLmState|predecessors[0].ticks[0].tick":                                "PANCAKE_LM_WIRE_TICK_REQUIRED",
	"PancakeBscLmState|predecessors[0].ticks[0].liquidity_gross":                     "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeBscLmState|predecessors[0].ticks[0].liquidity_net":                       "PANCAKE_LM_WIRE_SIGNED_WIDTH",
	"PancakeBscLmState|predecessors[0].ticks[0].reward_growth_outside":               "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeBscLmState|predecessors[0].flags":                                        "ACCEPT",
	"PancakeLmState|core":                                                            "PANCAKE_LM_WIRE_CORE_REQUIRED",
	"PancakeLmState|core.sqrt_price_x96":                                             "V3_AMOUNT_REQUIRED",
	"PancakeLmState|core.tick":                                                       "V3_PRICE_TICK_MISMATCH",
	"PancakeLmState|core.liquidity":                                                  "V3_AMOUNT_REQUIRED",
	"PancakeLmState|core.tick_spacing":                                               "V3_STATE_LIMIT",
	"PancakeLmState|core.factory":                                                    "POOL_FACTORY_IDENTITY",
	"PancakeLmState|core.code_sha256":                                                "V3_CODE_IDENTITY",
	"PancakeLmState|core.max_steps":                                                  "V3_STATE_LIMIT",
	"PancakeLmState|core.tick_words":                                                 "V3_STATE_LIMIT",
	"PancakeLmState|core.tick_words[0].word_pos":                                     "V3_BITMAP_SEQUENCE",
	"PancakeLmState|core.tick_words[0].bitmap":                                       "V3_AMOUNT_REQUIRED",
	"PancakeLmState|core.ticks":                                                      "V3_INCOMPLETE_TICKS",
	"PancakeLmState|core.ticks[0].tick":                                              "V3_INCOMPLETE_TICKS",
	"PancakeLmState|core.ticks[0].liquidity_gross":                                   "V3_AMOUNT_REQUIRED",
	"PancakeLmState|core.ticks[0].liquidity_net_i128_be":                             "V3_LIQUIDITY_NET_WIDTH",
	"PancakeLmState|core.fee_protocol":                                               "PANCAKE_LM_CORE_OBSERVATION_BINDING",
	"PancakeLmState|core.factory_code_sha256":                                        "PANCAKE_LM_CODE_DIGEST",
	"PancakeLmState|core.implementation":                                             "ACCEPT",
	"PancakeLmState|core.implementation_code_sha256":                                 "ACCEPT",
	"PancakeLmState|core.swap_fees":                                                  "ACCEPT",
	"PancakeLmState|core.oracle":                                                     "ACCEPT",
	"PancakeLmState|tick":                                                            "PANCAKE_LM_WIRE_TICK_REQUIRED",
	"PancakeLmState|fee_protocol":                                                    "PANCAKE_LM_WIRE_FEE_PROTOCOL_REQUIRED",
	"PancakeLmState|pool_template_sha256":                                            "PANCAKE_LM_CODE_OR_LOCK",
	"PancakeLmState|factory_template_sha256":                                         "PANCAKE_LM_CODE_OR_LOCK",
	"PancakeLmState|token0_code_sha256":                                              "PANCAKE_LM_CODE_DIGEST",
	"PancakeLmState|token1_code_sha256":                                              "PANCAKE_LM_CODE_DIGEST",
	"PancakeLmState|factory_registered":                                              "PANCAKE_LM_WIRE_FACTORY_REGISTERED_REQUIRED",
	"PancakeLmState|master_chef":                                                     "PANCAKE_LM_WIRE_MASTER_CHEF_REQUIRED",
	"PancakeLmState|master_chef.address":                                             "PANCAKE_LM_IDENTITY",
	"PancakeLmState|master_chef.code_sha256":                                         "PANCAKE_LM_MASTER_CHEF_IDENTITY",
	"PancakeLmState|master_chef.template_sha256":                                     "PANCAKE_LM_MASTER_CHEF_IDENTITY",
	"PancakeLmState|master_chef.cake":                                                "PANCAKE_LM_IDENTITY",
	"PancakeLmState|master_chef.weth":                                                "PANCAKE_LM_IDENTITY",
	"PancakeLmState|master_chef.position_manager":                                    "PANCAKE_LM_IDENTITY",
	"PancakeLmState|master_chef.pool_pid":                                            "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeLmState|master_chef.pool_address":                                        "PANCAKE_LM_IDENTITY",
	"PancakeLmState|master_chef.pool_token0":                                         "PANCAKE_LM_IDENTITY",
	"PancakeLmState|master_chef.pool_token1":                                         "PANCAKE_LM_IDENTITY",
	"PancakeLmState|master_chef.pool_fee":                                            "PANCAKE_LM_WIRE_POOL_FEE_REQUIRED",
	"PancakeLmState|master_chef.pool_alloc_point":                                    "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeLmState|master_chef.total_alloc_point":                                   "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeLmState|master_chef.latest_period_cake_per_second":                       "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeLmState|master_chef.latest_period_end_time":                              "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeLmState|master_chef.view_reward_per_second":                              "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeLmState|master_chef.view_end_time":                                       "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeLmState|lm":                                                              "PANCAKE_LM_WIRE_LM_REQUIRED",
	"PancakeLmState|lm.address":                                                      "PANCAKE_LM_IDENTITY",
	"PancakeLmState|lm.code_sha256":                                                  "PANCAKE_LM_IMPLEMENTATION",
	"PancakeLmState|lm.template_sha256":                                              "PANCAKE_LM_IMPLEMENTATION",
	"PancakeLmState|lm.pool":                                                         "PANCAKE_LM_IDENTITY",
	"PancakeLmState|lm.master_chef":                                                  "PANCAKE_LM_IDENTITY",
	"PancakeLmState|lm.reward_growth_global":                                         "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeLmState|lm.liquidity":                                                    "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeLmState|lm.last_reward_timestamp":                                        "PANCAKE_LM_WIRE_LAST_REWARD_TIMESTAMP_REQUIRED",
	"PancakeLmState|lm.ticks":                                                        "PANCAKE_LM_COMPLETE_TICK_SCOPE",
	"PancakeLmState|lm.ticks[0].tick":                                                "PANCAKE_LM_WIRE_TICK_REQUIRED",
	"PancakeLmState|lm.ticks[0].liquidity_gross":                                     "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeLmState|lm.ticks[0].liquidity_net":                                       "PANCAKE_LM_WIRE_SIGNED_WIDTH",
	"PancakeLmState|lm.ticks[0].reward_growth_outside":                               "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeLmState|raw_balance0":                                                    "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeLmState|raw_balance1":                                                    "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeLmState|fee_growth_global0":                                              "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeLmState|fee_growth_global1":                                              "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeLmState|protocol_fees0":                                                  "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeLmState|protocol_fees1":                                                  "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeLmState|max_liquidity_per_tick":                                          "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeLmState|observation_index":                                               "PANCAKE_LM_WIRE_OBSERVATION_INDEX_REQUIRED",
	"PancakeLmState|observation_cardinality":                                         "PANCAKE_LM_WIRE_OBSERVATION_CARDINALITY_REQUIRED",
	"PancakeLmState|observation_cardinality_next":                                    "PANCAKE_LM_WIRE_OBSERVATION_CARDINALITY_NEXT_REQUIRED",
	"PancakeLmState|unlocked":                                                        "PANCAKE_LM_WIRE_UNLOCKED_REQUIRED",
	"PancakeLmState|ticks":                                                           "PANCAKE_LM_COMPLETE_TICK_SCOPE",
	"PancakeLmState|ticks[0].tick":                                                   "PANCAKE_LM_WIRE_TICK_REQUIRED",
	"PancakeLmState|ticks[0].liquidity_gross":                                        "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeLmState|ticks[0].liquidity_net":                                          "PANCAKE_LM_WIRE_SIGNED_WIDTH",
	"PancakeLmState|ticks[0].fee_growth_outside0":                                    "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeLmState|ticks[0].fee_growth_outside1":                                    "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeLmState|ticks[0].tick_cumulative_outside":                                "PANCAKE_LM_WIRE_SIGNED_WIDTH",
	"PancakeLmState|ticks[0].seconds_per_liquidity_outside_x128":                     "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeLmState|ticks[0].seconds_outside":                                        "PANCAKE_LM_WIRE_SECONDS_OUTSIDE_REQUIRED",
	"PancakeLmState|ticks[0].initialized":                                            "PANCAKE_LM_WIRE_INITIALIZED_REQUIRED",
	"PancakeLmState|observations":                                                    "PANCAKE_LM_OBSERVATION_SCOPE",
	"PancakeLmState|observations[0].block_timestamp":                                 "PANCAKE_LM_WIRE_BLOCK_TIMESTAMP_REQUIRED",
	"PancakeLmState|observations[0].tick_cumulative":                                 "PANCAKE_LM_WIRE_SIGNED_WIDTH",
	"PancakeLmState|observations[0].seconds_per_liquidity_cumulative_x128":           "PANCAKE_LM_WIRE_AMOUNT_REQUIRED",
	"PancakeLmState|observations[0].initialized":                                     "PANCAKE_LM_WIRE_INITIALIZED_REQUIRED",
	"PancakeLmState|block_hash":                                                      "PANCAKE_LM_BANK",
	"PancakeLmState|block_number":                                                    "PANCAKE_LM_WIRE_BLOCK_NUMBER_REQUIRED",
	"PancakeLmState|timestamp":                                                       "PANCAKE_LM_WIRE_TIMESTAMP_REQUIRED",
	"PancakeLmState|max_observations":                                                "PANCAKE_LM_WIRE_MAX_OBSERVATIONS_REQUIRED",
	"PancakeLmState|derived":                                                         "PANCAKE_LM_WIRE_DERIVED_REQUIRED",
}

var cwClearAcceptReason = map[string]string{
	"InfinityBinState|block_number":                            "proto3 scalar has a defined zero-value default and this field is optional on the wire",
	"InfinityBinState|detached_active":                         "optional nested state may be absent and the decoder preserves the documented nil/default state",
	"InfinityBinState|hook_model":                              "optional nested state may be absent and the decoder preserves the documented nil/default state",
	"InfinityBinState|lp_fee":                                  "proto3 scalar has a defined zero-value default and this field is optional on the wire",
	"InfinityBinState|protocol_fee0":                           "proto3 scalar has a defined zero-value default and this field is optional on the wire",
	"InfinityBinState|protocol_fee1":                           "proto3 scalar has a defined zero-value default and this field is optional on the wire",
	"InfinityBinState|token0_code_sha256":                      "zero-length code digest is an explicitly permitted optional identity value in both wire decoders",
	"PancakeBscLmState|ledger.core.implementation":             "proto3 scalar has a defined zero-value default and this field is optional on the wire",
	"PancakeBscLmState|ledger.core.implementation_code_sha256": "zero-length code digest is an explicitly permitted optional identity value in both wire decoders",
	"PancakeBscLmState|ledger.core.oracle":                     "optional nested state may be absent and the decoder preserves the documented nil/default state",
	"PancakeBscLmState|ledger.core.swap_fees":                  "optional nested state may be absent and the decoder preserves the documented nil/default state",
	"PancakeBscLmState|predecessors[0].flags":                  "the first predecessor has no required migration flags when its local slots are retained",
	"PancakeLmState|core.implementation":                       "proto3 scalar has a defined zero-value default and this field is optional on the wire",
	"PancakeLmState|core.implementation_code_sha256":           "zero-length code digest is an explicitly permitted optional identity value in both wire decoders",
	"PancakeLmState|core.oracle":                               "optional nested state may be absent and the decoder preserves the documented nil/default state",
	"PancakeLmState|core.swap_fees":                            "optional nested state may be absent and the decoder preserves the documented nil/default state",
	"SingletonAdvancedState|hook_model":                        "optional nested state may be absent and the decoder preserves the documented nil/default state",
	"SingletonAdvancedState|snapshot.protocol_fee0":            "proto3 scalar has a defined zero-value default and this field is optional on the wire",
	"SingletonAdvancedState|snapshot.protocol_fee1":            "proto3 scalar has a defined zero-value default and this field is optional on the wire",
	"SingletonCLState|lp_fee":                                  "proto3 scalar has a defined zero-value default and this field is optional on the wire",
	"SingletonCLState|parameters":                              "parameters are an optional bytes value and an omitted proto3 value is represented by the empty default",
	"SingletonCLState|protocol_fee0":                           "proto3 scalar has a defined zero-value default and this field is optional on the wire",
	"SingletonCLState|protocol_fee1":                           "proto3 scalar has a defined zero-value default and this field is optional on the wire",
	"SlipstreamState|core.fee_protocol":                        "proto3 scalar has a defined zero-value default and this field is optional on the wire",
	"SlipstreamState|core.oracle":                              "optional nested state may be absent and the decoder preserves the documented nil/default state",
	"SlipstreamState|core.swap_fees":                           "optional nested state may be absent and the decoder preserves the documented nil/default state",
	"SlipstreamState|unstaked_fee_module.code_sha256":          "zero-length code digest is an explicitly permitted optional identity value in both wire decoders",
	"SlipstreamState|unstaked_fee_module.dynamic":              "optional nested state may be absent and the decoder preserves the documented nil/default state",
	"SlipstreamState|unstaked_fee_module.template_sha256":      "zero-length code digest is an explicitly permitted optional identity value in both wire decoders",
	"V3State|factory_code_sha256":                              "zero-length code digest is an explicitly permitted optional identity value in both wire decoders",
	"V3State|fee_protocol":                                     "proto3 scalar has a defined zero-value default and this field is optional on the wire",
	"V3State|implementation":                                   "proto3 scalar has a defined zero-value default and this field is optional on the wire",
	"V3State|implementation_code_sha256":                       "zero-length code digest is an explicitly permitted optional identity value in both wire decoders",
	"V3State|oracle":                                           "optional nested state may be absent and the decoder preserves the documented nil/default state",
	"V3State|oracle.latest_observation.block_timestamp":        "proto3 scalar has a defined zero-value default and this field is optional on the wire",
	"V3State|oracle.observation_index":                         "proto3 scalar has a defined zero-value default and this field is optional on the wire",
	"V3State|oracle.ticks[0].seconds_outside":                  "proto3 scalar has a defined zero-value default and this field is optional on the wire",
	"V3State|swap_fees":                                        "optional nested state may be absent and the decoder preserves the documented nil/default state",
}

var cwByteExpected = map[string]string{
	"V2SwapState|raw_balance0.uint256_be|short":                                                       "UINT256_REQUIRES_32_BE_BYTES",
	"V2SwapState|raw_balance0.uint256_be|long":                                                        "UINT256_REQUIRES_32_BE_BYTES",
	"V2SwapState|raw_balance1.uint256_be|short":                                                       "UINT256_REQUIRES_32_BE_BYTES",
	"V2SwapState|raw_balance1.uint256_be|long":                                                        "UINT256_REQUIRES_32_BE_BYTES",
	"V2SwapState|price0_cumulative_last.uint256_be|short":                                             "UINT256_REQUIRES_32_BE_BYTES",
	"V2SwapState|price0_cumulative_last.uint256_be|long":                                              "UINT256_REQUIRES_32_BE_BYTES",
	"V2SwapState|price1_cumulative_last.uint256_be|short":                                             "UINT256_REQUIRES_32_BE_BYTES",
	"V2SwapState|price1_cumulative_last.uint256_be|long":                                              "UINT256_REQUIRES_32_BE_BYTES",
	"V2SwapState|factory_code_sha256|short":                                                           "V2_SWAP_WIRE_WIDTH",
	"V2SwapState|factory_code_sha256|long":                                                            "V2_SWAP_WIRE_WIDTH",
	"V2SwapState|bank_block_hash|short":                                                               "V2_SWAP_WIRE_WIDTH",
	"V2SwapState|bank_block_hash|long":                                                                "V2_SWAP_WIRE_WIDTH",
	"V3State|sqrt_price_x96.uint256_be|short":                                                         "UINT256_REQUIRES_32_BE_BYTES",
	"V3State|sqrt_price_x96.uint256_be|long":                                                          "UINT256_REQUIRES_32_BE_BYTES",
	"V3State|liquidity.uint256_be|short":                                                              "UINT256_REQUIRES_32_BE_BYTES",
	"V3State|liquidity.uint256_be|long":                                                               "UINT256_REQUIRES_32_BE_BYTES",
	"V3State|code_sha256|short":                                                                       "V3_CODE_IDENTITY",
	"V3State|code_sha256|long":                                                                        "V3_CODE_IDENTITY",
	"V3State|tick_words[0].bitmap.uint256_be|short":                                                   "UINT256_REQUIRES_32_BE_BYTES",
	"V3State|tick_words[0].bitmap.uint256_be|long":                                                    "UINT256_REQUIRES_32_BE_BYTES",
	"V3State|ticks[0].liquidity_gross.uint256_be|short":                                               "UINT256_REQUIRES_32_BE_BYTES",
	"V3State|ticks[0].liquidity_gross.uint256_be|long":                                                "UINT256_REQUIRES_32_BE_BYTES",
	"V3State|ticks[0].liquidity_net_i128_be|short":                                                    "V3_LIQUIDITY_NET_WIDTH",
	"V3State|ticks[0].liquidity_net_i128_be|long":                                                     "V3_LIQUIDITY_NET_WIDTH",
	"V3State|factory_code_sha256|short":                                                               "V3_FACTORY_CODE",
	"V3State|factory_code_sha256|long":                                                                "V3_FACTORY_CODE",
	"V3State|implementation_code_sha256|short":                                                        "V3_IMPLEMENTATION_IDENTITY",
	"V3State|implementation_code_sha256|long":                                                         "V3_IMPLEMENTATION_IDENTITY",
	"V3State|swap_fees.fee_growth_global0_x128.uint256_be|short":                                      "UINT256_REQUIRES_32_BE_BYTES",
	"V3State|swap_fees.fee_growth_global0_x128.uint256_be|long":                                       "UINT256_REQUIRES_32_BE_BYTES",
	"V3State|swap_fees.fee_growth_global1_x128.uint256_be|short":                                      "UINT256_REQUIRES_32_BE_BYTES",
	"V3State|swap_fees.fee_growth_global1_x128.uint256_be|long":                                       "UINT256_REQUIRES_32_BE_BYTES",
	"V3State|swap_fees.protocol_fees0.uint256_be|short":                                               "UINT256_REQUIRES_32_BE_BYTES",
	"V3State|swap_fees.protocol_fees0.uint256_be|long":                                                "UINT256_REQUIRES_32_BE_BYTES",
	"V3State|swap_fees.protocol_fees1.uint256_be|short":                                               "UINT256_REQUIRES_32_BE_BYTES",
	"V3State|swap_fees.protocol_fees1.uint256_be|long":                                                "UINT256_REQUIRES_32_BE_BYTES",
	"V3State|swap_fees.ticks[0].fee_growth_outside0_x128.uint256_be|short":                            "UINT256_REQUIRES_32_BE_BYTES",
	"V3State|swap_fees.ticks[0].fee_growth_outside0_x128.uint256_be|long":                             "UINT256_REQUIRES_32_BE_BYTES",
	"V3State|swap_fees.ticks[0].fee_growth_outside1_x128.uint256_be|short":                            "UINT256_REQUIRES_32_BE_BYTES",
	"V3State|swap_fees.ticks[0].fee_growth_outside1_x128.uint256_be|long":                             "UINT256_REQUIRES_32_BE_BYTES",
	"V3State|oracle.latest_observation.tick_cumulative|short":                                         "V3_ORACLE_SIGNED_WIDTH",
	"V3State|oracle.latest_observation.tick_cumulative|long":                                          "V3_ORACLE_SIGNED_WIDTH",
	"V3State|oracle.latest_observation.seconds_per_liquidity_cumulative_x128.uint256_be|short":        "UINT256_REQUIRES_32_BE_BYTES",
	"V3State|oracle.latest_observation.seconds_per_liquidity_cumulative_x128.uint256_be|long":         "UINT256_REQUIRES_32_BE_BYTES",
	"V3State|oracle.ticks[0].tick_cumulative_outside|short":                                           "V3_ORACLE_SIGNED_WIDTH",
	"V3State|oracle.ticks[0].tick_cumulative_outside|long":                                            "V3_ORACLE_SIGNED_WIDTH",
	"V3State|oracle.ticks[0].seconds_per_liquidity_outside_x128.uint256_be|short":                     "UINT256_REQUIRES_32_BE_BYTES",
	"V3State|oracle.ticks[0].seconds_per_liquidity_outside_x128.uint256_be|long":                      "UINT256_REQUIRES_32_BE_BYTES",
	"SingletonCLState|manager_code_sha256|short":                                                      "SINGLETON_WIRE_REQUIRED",
	"SingletonCLState|manager_code_sha256|long":                                                       "SINGLETON_WIRE_REQUIRED",
	"SingletonCLState|pool_id|short":                                                                  "SINGLETON_WIRE_REQUIRED",
	"SingletonCLState|pool_id|long":                                                                   "SINGLETON_WIRE_REQUIRED",
	"SingletonCLState|parameters|short":                                                               "SINGLETON_WIRE_REQUIRED",
	"SingletonCLState|parameters|long":                                                                "SINGLETON_WIRE_REQUIRED",
	"SingletonCLState|core.sqrt_price_x96.uint256_be|short":                                           "UINT256_REQUIRES_32_BE_BYTES",
	"SingletonCLState|core.sqrt_price_x96.uint256_be|long":                                            "UINT256_REQUIRES_32_BE_BYTES",
	"SingletonCLState|core.liquidity.uint256_be|short":                                                "UINT256_REQUIRES_32_BE_BYTES",
	"SingletonCLState|core.liquidity.uint256_be|long":                                                 "UINT256_REQUIRES_32_BE_BYTES",
	"SingletonCLState|core.tick_words[0].bitmap.uint256_be|short":                                     "UINT256_REQUIRES_32_BE_BYTES",
	"SingletonCLState|core.tick_words[0].bitmap.uint256_be|long":                                      "UINT256_REQUIRES_32_BE_BYTES",
	"SingletonCLState|core.ticks[0].liquidity_gross.uint256_be|short":                                 "UINT256_REQUIRES_32_BE_BYTES",
	"SingletonCLState|core.ticks[0].liquidity_gross.uint256_be|long":                                  "UINT256_REQUIRES_32_BE_BYTES",
	"SingletonCLState|core.ticks[0].liquidity_net_i128_be|short":                                      "SINGLETON_NET_WIDTH",
	"SingletonCLState|core.ticks[0].liquidity_net_i128_be|long":                                       "SINGLETON_NET_WIDTH",
	"SingletonAdvancedState|snapshot_block_hash|short":                                                "SINGLETON_ADVANCED_WIRE_REQUIRED",
	"SingletonAdvancedState|snapshot_block_hash|long":                                                 "SINGLETON_ADVANCED_WIRE_REQUIRED",
	"SingletonAdvancedState|snapshot.manager_code_sha256|short":                                       "SINGLETON_WIRE_REQUIRED",
	"SingletonAdvancedState|snapshot.manager_code_sha256|long":                                        "SINGLETON_WIRE_REQUIRED",
	"SingletonAdvancedState|snapshot.pool_id|short":                                                   "SINGLETON_WIRE_REQUIRED",
	"SingletonAdvancedState|snapshot.pool_id|long":                                                    "SINGLETON_WIRE_REQUIRED",
	"SingletonAdvancedState|snapshot.parameters|short":                                                "SINGLETON_WIRE_REQUIRED",
	"SingletonAdvancedState|snapshot.parameters|long":                                                 "SINGLETON_WIRE_REQUIRED",
	"SingletonAdvancedState|snapshot.core.sqrt_price_x96.uint256_be|short":                            "UINT256_REQUIRES_32_BE_BYTES",
	"SingletonAdvancedState|snapshot.core.sqrt_price_x96.uint256_be|long":                             "UINT256_REQUIRES_32_BE_BYTES",
	"SingletonAdvancedState|snapshot.core.liquidity.uint256_be|short":                                 "UINT256_REQUIRES_32_BE_BYTES",
	"SingletonAdvancedState|snapshot.core.liquidity.uint256_be|long":                                  "UINT256_REQUIRES_32_BE_BYTES",
	"SingletonAdvancedState|snapshot.core.tick_words[0].bitmap.uint256_be|short":                      "UINT256_REQUIRES_32_BE_BYTES",
	"SingletonAdvancedState|snapshot.core.tick_words[0].bitmap.uint256_be|long":                       "UINT256_REQUIRES_32_BE_BYTES",
	"SingletonAdvancedState|snapshot.core.ticks[0].liquidity_gross.uint256_be|short":                  "UINT256_REQUIRES_32_BE_BYTES",
	"SingletonAdvancedState|snapshot.core.ticks[0].liquidity_gross.uint256_be|long":                   "UINT256_REQUIRES_32_BE_BYTES",
	"SingletonAdvancedState|snapshot.core.ticks[0].liquidity_net_i128_be|short":                       "SINGLETON_NET_WIDTH",
	"SingletonAdvancedState|snapshot.core.ticks[0].liquidity_net_i128_be|long":                        "SINGLETON_NET_WIDTH",
	"InfinityBinState|manager_code_sha256|short":                                                      "INFINITY_BIN_WIRE_DIGEST_WIDTH",
	"InfinityBinState|manager_code_sha256|long":                                                       "INFINITY_BIN_WIRE_DIGEST_WIDTH",
	"InfinityBinState|vault_code_sha256|short":                                                        "INFINITY_BIN_WIRE_DIGEST_WIDTH",
	"InfinityBinState|vault_code_sha256|long":                                                         "INFINITY_BIN_WIRE_DIGEST_WIDTH",
	"InfinityBinState|pool_id|short":                                                                  "INFINITY_BIN_WIRE_DIGEST_WIDTH",
	"InfinityBinState|pool_id|long":                                                                   "INFINITY_BIN_WIRE_DIGEST_WIDTH",
	"InfinityBinState|parameters|short":                                                               "INFINITY_BIN_WIRE_DIGEST_WIDTH",
	"InfinityBinState|parameters|long":                                                                "INFINITY_BIN_WIRE_DIGEST_WIDTH",
	"InfinityBinState|token0_code_sha256|short":                                                       "INFINITY_BIN_WIRE_DIGEST_WIDTH",
	"InfinityBinState|token0_code_sha256|long":                                                        "INFINITY_BIN_WIRE_DIGEST_WIDTH",
	"InfinityBinState|token1_code_sha256|short":                                                       "INFINITY_BIN_WIRE_DIGEST_WIDTH",
	"InfinityBinState|token1_code_sha256|long":                                                        "INFINITY_BIN_WIRE_DIGEST_WIDTH",
	"InfinityBinState|tree_level0.uint256_be|short":                                                   "UINT256_REQUIRES_32_BE_BYTES",
	"InfinityBinState|tree_level0.uint256_be|long":                                                    "UINT256_REQUIRES_32_BE_BYTES",
	"InfinityBinState|tree_level1[0].value.uint256_be|short":                                          "UINT256_REQUIRES_32_BE_BYTES",
	"InfinityBinState|tree_level1[0].value.uint256_be|long":                                           "UINT256_REQUIRES_32_BE_BYTES",
	"InfinityBinState|tree_level2[0].value.uint256_be|short":                                          "UINT256_REQUIRES_32_BE_BYTES",
	"InfinityBinState|tree_level2[0].value.uint256_be|long":                                           "UINT256_REQUIRES_32_BE_BYTES",
	"InfinityBinState|bins[0].reserve0.uint256_be|short":                                              "UINT256_REQUIRES_32_BE_BYTES",
	"InfinityBinState|bins[0].reserve0.uint256_be|long":                                               "UINT256_REQUIRES_32_BE_BYTES",
	"InfinityBinState|bins[0].reserve1.uint256_be|short":                                              "UINT256_REQUIRES_32_BE_BYTES",
	"InfinityBinState|bins[0].reserve1.uint256_be|long":                                               "UINT256_REQUIRES_32_BE_BYTES",
	"InfinityBinState|bins[0].total_shares.uint256_be|short":                                          "UINT256_REQUIRES_32_BE_BYTES",
	"InfinityBinState|bins[0].total_shares.uint256_be|long":                                           "UINT256_REQUIRES_32_BE_BYTES",
	"InfinityBinState|app_reserve0.uint256_be|short":                                                  "UINT256_REQUIRES_32_BE_BYTES",
	"InfinityBinState|app_reserve0.uint256_be|long":                                                   "UINT256_REQUIRES_32_BE_BYTES",
	"InfinityBinState|app_reserve1.uint256_be|short":                                                  "UINT256_REQUIRES_32_BE_BYTES",
	"InfinityBinState|app_reserve1.uint256_be|long":                                                   "UINT256_REQUIRES_32_BE_BYTES",
	"InfinityBinState|protocol_fees0.uint256_be|short":                                                "UINT256_REQUIRES_32_BE_BYTES",
	"InfinityBinState|protocol_fees0.uint256_be|long":                                                 "UINT256_REQUIRES_32_BE_BYTES",
	"InfinityBinState|protocol_fees1.uint256_be|short":                                                "UINT256_REQUIRES_32_BE_BYTES",
	"InfinityBinState|protocol_fees1.uint256_be|long":                                                 "UINT256_REQUIRES_32_BE_BYTES",
	"InfinityBinState|block_hash|short":                                                               "INFINITY_BIN_WIRE_DIGEST_WIDTH",
	"InfinityBinState|block_hash|long":                                                                "INFINITY_BIN_WIRE_DIGEST_WIDTH",
	"InfinityBinState|detached_active.reserve0.uint256_be|short":                                      "UINT256_REQUIRES_32_BE_BYTES",
	"InfinityBinState|detached_active.reserve0.uint256_be|long":                                       "UINT256_REQUIRES_32_BE_BYTES",
	"InfinityBinState|detached_active.reserve1.uint256_be|short":                                      "UINT256_REQUIRES_32_BE_BYTES",
	"InfinityBinState|detached_active.reserve1.uint256_be|long":                                       "UINT256_REQUIRES_32_BE_BYTES",
	"InfinityBinState|detached_active.total_shares.uint256_be|short":                                  "UINT256_REQUIRES_32_BE_BYTES",
	"InfinityBinState|detached_active.total_shares.uint256_be|long":                                   "UINT256_REQUIRES_32_BE_BYTES",
	"LfjState|code_sha256|short":                                                                      "LFJ_WIRE_DIGEST_WIDTH",
	"LfjState|code_sha256|long":                                                                       "LFJ_WIRE_DIGEST_WIDTH",
	"LfjState|implementation_code_sha256|short":                                                       "LFJ_WIRE_DIGEST_WIDTH",
	"LfjState|implementation_code_sha256|long":                                                        "LFJ_WIRE_DIGEST_WIDTH",
	"LfjState|factory_code_sha256|short":                                                              "LFJ_WIRE_DIGEST_WIDTH",
	"LfjState|factory_code_sha256|long":                                                               "LFJ_WIRE_DIGEST_WIDTH",
	"LfjState|token0_code_sha256|short":                                                               "LFJ_WIRE_DIGEST_WIDTH",
	"LfjState|token0_code_sha256|long":                                                                "LFJ_WIRE_DIGEST_WIDTH",
	"LfjState|token1_code_sha256|short":                                                               "LFJ_WIRE_DIGEST_WIDTH",
	"LfjState|token1_code_sha256|long":                                                                "LFJ_WIRE_DIGEST_WIDTH",
	"LfjState|block_hash|short":                                                                       "LFJ_WIRE_DIGEST_WIDTH",
	"LfjState|block_hash|long":                                                                        "LFJ_WIRE_DIGEST_WIDTH",
	"LfjState|parameters.uint256_be|short":                                                            "UINT256_REQUIRES_32_BE_BYTES",
	"LfjState|parameters.uint256_be|long":                                                             "UINT256_REQUIRES_32_BE_BYTES",
	"LfjState|raw_reserve0.uint256_be|short":                                                          "UINT256_REQUIRES_32_BE_BYTES",
	"LfjState|raw_reserve0.uint256_be|long":                                                           "UINT256_REQUIRES_32_BE_BYTES",
	"LfjState|raw_reserve1.uint256_be|short":                                                          "UINT256_REQUIRES_32_BE_BYTES",
	"LfjState|raw_reserve1.uint256_be|long":                                                           "UINT256_REQUIRES_32_BE_BYTES",
	"LfjState|protocol_fees0.uint256_be|short":                                                        "UINT256_REQUIRES_32_BE_BYTES",
	"LfjState|protocol_fees0.uint256_be|long":                                                         "UINT256_REQUIRES_32_BE_BYTES",
	"LfjState|protocol_fees1.uint256_be|short":                                                        "UINT256_REQUIRES_32_BE_BYTES",
	"LfjState|protocol_fees1.uint256_be|long":                                                         "UINT256_REQUIRES_32_BE_BYTES",
	"LfjState|bins[0].reserve0.uint256_be|short":                                                      "UINT256_REQUIRES_32_BE_BYTES",
	"LfjState|bins[0].reserve0.uint256_be|long":                                                       "UINT256_REQUIRES_32_BE_BYTES",
	"LfjState|bins[0].reserve1.uint256_be|short":                                                      "UINT256_REQUIRES_32_BE_BYTES",
	"LfjState|bins[0].reserve1.uint256_be|long":                                                       "UINT256_REQUIRES_32_BE_BYTES",
	"LfjState|bins[0].total_shares.uint256_be|short":                                                  "UINT256_REQUIRES_32_BE_BYTES",
	"LfjState|bins[0].total_shares.uint256_be|long":                                                   "UINT256_REQUIRES_32_BE_BYTES",
	"LfjState|oracle_samples[0].data.uint256_be|short":                                                "UINT256_REQUIRES_32_BE_BYTES",
	"LfjState|oracle_samples[0].data.uint256_be|long":                                                 "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|core.sqrt_price_x96.uint256_be|short":                                            "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|core.sqrt_price_x96.uint256_be|long":                                             "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|core.liquidity.uint256_be|short":                                                 "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|core.liquidity.uint256_be|long":                                                  "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|core.code_sha256|short":                                                          "V3_CODE_IDENTITY",
	"SlipstreamState|core.code_sha256|long":                                                           "V3_CODE_IDENTITY",
	"SlipstreamState|core.tick_words[0].bitmap.uint256_be|short":                                      "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|core.tick_words[0].bitmap.uint256_be|long":                                       "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|core.ticks[0].liquidity_gross.uint256_be|short":                                  "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|core.ticks[0].liquidity_gross.uint256_be|long":                                   "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|core.ticks[0].liquidity_net_i128_be|short":                                       "V3_LIQUIDITY_NET_WIDTH",
	"SlipstreamState|core.ticks[0].liquidity_net_i128_be|long":                                        "V3_LIQUIDITY_NET_WIDTH",
	"SlipstreamState|core.factory_code_sha256|short":                                                  "V3_FACTORY_CODE",
	"SlipstreamState|core.factory_code_sha256|long":                                                   "V3_FACTORY_CODE",
	"SlipstreamState|core.implementation_code_sha256|short":                                           "V3_IMPLEMENTATION_IDENTITY",
	"SlipstreamState|core.implementation_code_sha256|long":                                            "V3_IMPLEMENTATION_IDENTITY",
	"SlipstreamState|implementation_template_sha256|short":                                            "SLIPSTREAM_WIRE_DIGEST_WIDTH",
	"SlipstreamState|implementation_template_sha256|long":                                             "SLIPSTREAM_WIRE_DIGEST_WIDTH",
	"SlipstreamState|factory_template_sha256|short":                                                   "SLIPSTREAM_WIRE_DIGEST_WIDTH",
	"SlipstreamState|factory_template_sha256|long":                                                    "SLIPSTREAM_WIRE_DIGEST_WIDTH",
	"SlipstreamState|token0_code_sha256|short":                                                        "SLIPSTREAM_WIRE_DIGEST_WIDTH",
	"SlipstreamState|token0_code_sha256|long":                                                         "SLIPSTREAM_WIRE_DIGEST_WIDTH",
	"SlipstreamState|token1_code_sha256|short":                                                        "SLIPSTREAM_WIRE_DIGEST_WIDTH",
	"SlipstreamState|token1_code_sha256|long":                                                         "SLIPSTREAM_WIRE_DIGEST_WIDTH",
	"SlipstreamState|voter_code_sha256|short":                                                         "SLIPSTREAM_WIRE_DIGEST_WIDTH",
	"SlipstreamState|voter_code_sha256|long":                                                          "SLIPSTREAM_WIRE_DIGEST_WIDTH",
	"SlipstreamState|swap_fee_module.code_sha256|short":                                               "SLIPSTREAM_WIRE_DIGEST_WIDTH",
	"SlipstreamState|swap_fee_module.code_sha256|long":                                                "SLIPSTREAM_WIRE_DIGEST_WIDTH",
	"SlipstreamState|swap_fee_module.template_sha256|short":                                           "SLIPSTREAM_WIRE_DIGEST_WIDTH",
	"SlipstreamState|swap_fee_module.template_sha256|long":                                            "SLIPSTREAM_WIRE_DIGEST_WIDTH",
	"SlipstreamState|unstaked_fee_module.code_sha256|short":                                           "SLIPSTREAM_WIRE_DIGEST_WIDTH",
	"SlipstreamState|unstaked_fee_module.code_sha256|long":                                            "SLIPSTREAM_WIRE_DIGEST_WIDTH",
	"SlipstreamState|unstaked_fee_module.template_sha256|short":                                       "SLIPSTREAM_WIRE_DIGEST_WIDTH",
	"SlipstreamState|unstaked_fee_module.template_sha256|long":                                        "SLIPSTREAM_WIRE_DIGEST_WIDTH",
	"SlipstreamState|raw_balance0.uint256_be|short":                                                   "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|raw_balance0.uint256_be|long":                                                    "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|raw_balance1.uint256_be|short":                                                   "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|raw_balance1.uint256_be|long":                                                    "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|fee_growth_global0.uint256_be|short":                                             "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|fee_growth_global0.uint256_be|long":                                              "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|fee_growth_global1.uint256_be|short":                                             "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|fee_growth_global1.uint256_be|long":                                              "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|reward_growth_global.uint256_be|short":                                           "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|reward_growth_global.uint256_be|long":                                            "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|gauge_fees0.uint256_be|short":                                                    "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|gauge_fees0.uint256_be|long":                                                     "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|gauge_fees1.uint256_be|short":                                                    "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|gauge_fees1.uint256_be|long":                                                     "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|reward_rate.uint256_be|short":                                                    "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|reward_rate.uint256_be|long":                                                     "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|reward_reserve.uint256_be|short":                                                 "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|reward_reserve.uint256_be|long":                                                  "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|period_finish.uint256_be|short":                                                  "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|period_finish.uint256_be|long":                                                   "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|rollover.uint256_be|short":                                                       "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|rollover.uint256_be|long":                                                        "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|staked_liquidity.uint256_be|short":                                               "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|staked_liquidity.uint256_be|long":                                                "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|max_liquidity_per_tick.uint256_be|short":                                         "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|max_liquidity_per_tick.uint256_be|long":                                          "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|ticks[0].liquidity_gross.uint256_be|short":                                       "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|ticks[0].liquidity_gross.uint256_be|long":                                        "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|ticks[0].liquidity_net|short":                                                    "SLIPSTREAM_WIRE_SIGNED_WIDTH",
	"SlipstreamState|ticks[0].liquidity_net|long":                                                     "SLIPSTREAM_WIRE_SIGNED_WIDTH",
	"SlipstreamState|ticks[0].staked_liquidity_net|short":                                             "SLIPSTREAM_WIRE_SIGNED_WIDTH",
	"SlipstreamState|ticks[0].staked_liquidity_net|long":                                              "SLIPSTREAM_WIRE_SIGNED_WIDTH",
	"SlipstreamState|ticks[0].fee_growth_outside0.uint256_be|short":                                   "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|ticks[0].fee_growth_outside0.uint256_be|long":                                    "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|ticks[0].fee_growth_outside1.uint256_be|short":                                   "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|ticks[0].fee_growth_outside1.uint256_be|long":                                    "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|ticks[0].reward_growth_outside.uint256_be|short":                                 "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|ticks[0].reward_growth_outside.uint256_be|long":                                  "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|ticks[0].tick_cumulative_outside|short":                                          "SLIPSTREAM_WIRE_SIGNED_WIDTH",
	"SlipstreamState|ticks[0].tick_cumulative_outside|long":                                           "SLIPSTREAM_WIRE_SIGNED_WIDTH",
	"SlipstreamState|ticks[0].seconds_per_liquidity_outside_x128.uint256_be|short":                    "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|ticks[0].seconds_per_liquidity_outside_x128.uint256_be|long":                     "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|observations[0].tick_cumulative|short":                                           "SLIPSTREAM_WIRE_SIGNED_WIDTH",
	"SlipstreamState|observations[0].tick_cumulative|long":                                            "SLIPSTREAM_WIRE_SIGNED_WIDTH",
	"SlipstreamState|observations[0].seconds_per_liquidity_cumulative_x128.uint256_be|short":          "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|observations[0].seconds_per_liquidity_cumulative_x128.uint256_be|long":           "UINT256_REQUIRES_32_BE_BYTES",
	"SlipstreamState|block_hash|short":                                                                "SLIPSTREAM_WIRE_DIGEST_WIDTH",
	"SlipstreamState|block_hash|long":                                                                 "SLIPSTREAM_WIRE_DIGEST_WIDTH",
	"PancakeLmState|core.sqrt_price_x96.uint256_be|short":                                             "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|core.sqrt_price_x96.uint256_be|long":                                              "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|core.liquidity.uint256_be|short":                                                  "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|core.liquidity.uint256_be|long":                                                   "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|core.code_sha256|short":                                                           "V3_CODE_IDENTITY",
	"PancakeLmState|core.code_sha256|long":                                                            "V3_CODE_IDENTITY",
	"PancakeLmState|core.tick_words[0].bitmap.uint256_be|short":                                       "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|core.tick_words[0].bitmap.uint256_be|long":                                        "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|core.ticks[0].liquidity_gross.uint256_be|short":                                   "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|core.ticks[0].liquidity_gross.uint256_be|long":                                    "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|core.ticks[0].liquidity_net_i128_be|short":                                        "V3_LIQUIDITY_NET_WIDTH",
	"PancakeLmState|core.ticks[0].liquidity_net_i128_be|long":                                         "V3_LIQUIDITY_NET_WIDTH",
	"PancakeLmState|core.factory_code_sha256|short":                                                   "V3_FACTORY_CODE",
	"PancakeLmState|core.factory_code_sha256|long":                                                    "V3_FACTORY_CODE",
	"PancakeLmState|core.implementation_code_sha256|short":                                            "V3_IMPLEMENTATION_IDENTITY",
	"PancakeLmState|core.implementation_code_sha256|long":                                             "V3_IMPLEMENTATION_IDENTITY",
	"PancakeLmState|pool_template_sha256|short":                                                       "PANCAKE_LM_WIRE_DIGEST_WIDTH",
	"PancakeLmState|pool_template_sha256|long":                                                        "PANCAKE_LM_WIRE_DIGEST_WIDTH",
	"PancakeLmState|factory_template_sha256|short":                                                    "PANCAKE_LM_WIRE_DIGEST_WIDTH",
	"PancakeLmState|factory_template_sha256|long":                                                     "PANCAKE_LM_WIRE_DIGEST_WIDTH",
	"PancakeLmState|token0_code_sha256|short":                                                         "PANCAKE_LM_WIRE_DIGEST_WIDTH",
	"PancakeLmState|token0_code_sha256|long":                                                          "PANCAKE_LM_WIRE_DIGEST_WIDTH",
	"PancakeLmState|token1_code_sha256|short":                                                         "PANCAKE_LM_WIRE_DIGEST_WIDTH",
	"PancakeLmState|token1_code_sha256|long":                                                          "PANCAKE_LM_WIRE_DIGEST_WIDTH",
	"PancakeLmState|master_chef.code_sha256|short":                                                    "PANCAKE_LM_WIRE_DIGEST_WIDTH",
	"PancakeLmState|master_chef.code_sha256|long":                                                     "PANCAKE_LM_WIRE_DIGEST_WIDTH",
	"PancakeLmState|master_chef.template_sha256|short":                                                "PANCAKE_LM_WIRE_DIGEST_WIDTH",
	"PancakeLmState|master_chef.template_sha256|long":                                                 "PANCAKE_LM_WIRE_DIGEST_WIDTH",
	"PancakeLmState|master_chef.pool_pid.uint256_be|short":                                            "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|master_chef.pool_pid.uint256_be|long":                                             "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|master_chef.pool_alloc_point.uint256_be|short":                                    "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|master_chef.pool_alloc_point.uint256_be|long":                                     "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|master_chef.total_alloc_point.uint256_be|short":                                   "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|master_chef.total_alloc_point.uint256_be|long":                                    "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|master_chef.latest_period_cake_per_second.uint256_be|short":                       "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|master_chef.latest_period_cake_per_second.uint256_be|long":                        "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|master_chef.latest_period_end_time.uint256_be|short":                              "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|master_chef.latest_period_end_time.uint256_be|long":                               "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|master_chef.view_reward_per_second.uint256_be|short":                              "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|master_chef.view_reward_per_second.uint256_be|long":                               "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|master_chef.view_end_time.uint256_be|short":                                       "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|master_chef.view_end_time.uint256_be|long":                                        "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|lm.code_sha256|short":                                                             "PANCAKE_LM_WIRE_DIGEST_WIDTH",
	"PancakeLmState|lm.code_sha256|long":                                                              "PANCAKE_LM_WIRE_DIGEST_WIDTH",
	"PancakeLmState|lm.template_sha256|short":                                                         "PANCAKE_LM_WIRE_DIGEST_WIDTH",
	"PancakeLmState|lm.template_sha256|long":                                                          "PANCAKE_LM_WIRE_DIGEST_WIDTH",
	"PancakeLmState|lm.reward_growth_global.uint256_be|short":                                         "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|lm.reward_growth_global.uint256_be|long":                                          "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|lm.liquidity.uint256_be|short":                                                    "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|lm.liquidity.uint256_be|long":                                                     "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|lm.ticks[0].liquidity_gross.uint256_be|short":                                     "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|lm.ticks[0].liquidity_gross.uint256_be|long":                                      "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|lm.ticks[0].liquidity_net|short":                                                  "PANCAKE_LM_WIRE_SIGNED_WIDTH",
	"PancakeLmState|lm.ticks[0].liquidity_net|long":                                                   "PANCAKE_LM_WIRE_SIGNED_WIDTH",
	"PancakeLmState|lm.ticks[0].reward_growth_outside.uint256_be|short":                               "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|lm.ticks[0].reward_growth_outside.uint256_be|long":                                "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|raw_balance0.uint256_be|short":                                                    "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|raw_balance0.uint256_be|long":                                                     "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|raw_balance1.uint256_be|short":                                                    "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|raw_balance1.uint256_be|long":                                                     "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|fee_growth_global0.uint256_be|short":                                              "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|fee_growth_global0.uint256_be|long":                                               "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|fee_growth_global1.uint256_be|short":                                              "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|fee_growth_global1.uint256_be|long":                                               "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|protocol_fees0.uint256_be|short":                                                  "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|protocol_fees0.uint256_be|long":                                                   "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|protocol_fees1.uint256_be|short":                                                  "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|protocol_fees1.uint256_be|long":                                                   "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|max_liquidity_per_tick.uint256_be|short":                                          "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|max_liquidity_per_tick.uint256_be|long":                                           "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|ticks[0].liquidity_gross.uint256_be|short":                                        "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|ticks[0].liquidity_gross.uint256_be|long":                                         "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|ticks[0].liquidity_net|short":                                                     "PANCAKE_LM_WIRE_SIGNED_WIDTH",
	"PancakeLmState|ticks[0].liquidity_net|long":                                                      "PANCAKE_LM_WIRE_SIGNED_WIDTH",
	"PancakeLmState|ticks[0].fee_growth_outside0.uint256_be|short":                                    "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|ticks[0].fee_growth_outside0.uint256_be|long":                                     "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|ticks[0].fee_growth_outside1.uint256_be|short":                                    "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|ticks[0].fee_growth_outside1.uint256_be|long":                                     "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|ticks[0].tick_cumulative_outside|short":                                           "PANCAKE_LM_WIRE_SIGNED_WIDTH",
	"PancakeLmState|ticks[0].tick_cumulative_outside|long":                                            "PANCAKE_LM_WIRE_SIGNED_WIDTH",
	"PancakeLmState|ticks[0].seconds_per_liquidity_outside_x128.uint256_be|short":                     "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|ticks[0].seconds_per_liquidity_outside_x128.uint256_be|long":                      "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|observations[0].tick_cumulative|short":                                            "PANCAKE_LM_WIRE_SIGNED_WIDTH",
	"PancakeLmState|observations[0].tick_cumulative|long":                                             "PANCAKE_LM_WIRE_SIGNED_WIDTH",
	"PancakeLmState|observations[0].seconds_per_liquidity_cumulative_x128.uint256_be|short":           "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|observations[0].seconds_per_liquidity_cumulative_x128.uint256_be|long":            "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeLmState|block_hash|short":                                                                 "PANCAKE_LM_WIRE_DIGEST_WIDTH",
	"PancakeLmState|block_hash|long":                                                                  "PANCAKE_LM_WIRE_DIGEST_WIDTH",
	"PancakeBscLmState|ledger.core.sqrt_price_x96.uint256_be|short":                                   "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.core.sqrt_price_x96.uint256_be|long":                                    "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.core.liquidity.uint256_be|short":                                        "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.core.liquidity.uint256_be|long":                                         "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.core.code_sha256|short":                                                 "V3_CODE_IDENTITY",
	"PancakeBscLmState|ledger.core.code_sha256|long":                                                  "V3_CODE_IDENTITY",
	"PancakeBscLmState|ledger.core.tick_words[0].bitmap.uint256_be|short":                             "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.core.tick_words[0].bitmap.uint256_be|long":                              "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.core.ticks[0].liquidity_gross.uint256_be|short":                         "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.core.ticks[0].liquidity_gross.uint256_be|long":                          "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.core.ticks[0].liquidity_net_i128_be|short":                              "V3_LIQUIDITY_NET_WIDTH",
	"PancakeBscLmState|ledger.core.ticks[0].liquidity_net_i128_be|long":                               "V3_LIQUIDITY_NET_WIDTH",
	"PancakeBscLmState|ledger.core.factory_code_sha256|short":                                         "V3_FACTORY_CODE",
	"PancakeBscLmState|ledger.core.factory_code_sha256|long":                                          "V3_FACTORY_CODE",
	"PancakeBscLmState|ledger.core.implementation_code_sha256|short":                                  "V3_IMPLEMENTATION_IDENTITY",
	"PancakeBscLmState|ledger.core.implementation_code_sha256|long":                                   "V3_IMPLEMENTATION_IDENTITY",
	"PancakeBscLmState|ledger.pool_template_sha256|short":                                             "BSC4_CODE_TEMPLATE",
	"PancakeBscLmState|ledger.pool_template_sha256|long":                                              "BSC4_CODE_TEMPLATE",
	"PancakeBscLmState|ledger.factory_template_sha256|short":                                          "BSC4_CODE_TEMPLATE",
	"PancakeBscLmState|ledger.factory_template_sha256|long":                                           "BSC4_CODE_TEMPLATE",
	"PancakeBscLmState|ledger.token0_code_sha256|short":                                               "PANCAKE_LM_WIRE_DIGEST_WIDTH",
	"PancakeBscLmState|ledger.token0_code_sha256|long":                                                "PANCAKE_LM_WIRE_DIGEST_WIDTH",
	"PancakeBscLmState|ledger.token1_code_sha256|short":                                               "PANCAKE_LM_WIRE_DIGEST_WIDTH",
	"PancakeBscLmState|ledger.token1_code_sha256|long":                                                "PANCAKE_LM_WIRE_DIGEST_WIDTH",
	"PancakeBscLmState|ledger.master_chef.code_sha256|short":                                          "PANCAKE_LM_WIRE_DIGEST_WIDTH",
	"PancakeBscLmState|ledger.master_chef.code_sha256|long":                                           "PANCAKE_LM_WIRE_DIGEST_WIDTH",
	"PancakeBscLmState|ledger.master_chef.template_sha256|short":                                      "BSC4_CODE_TEMPLATE",
	"PancakeBscLmState|ledger.master_chef.template_sha256|long":                                       "BSC4_CODE_TEMPLATE",
	"PancakeBscLmState|ledger.master_chef.pool_pid.uint256_be|short":                                  "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.master_chef.pool_pid.uint256_be|long":                                   "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.master_chef.pool_alloc_point.uint256_be|short":                          "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.master_chef.pool_alloc_point.uint256_be|long":                           "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.master_chef.total_alloc_point.uint256_be|short":                         "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.master_chef.total_alloc_point.uint256_be|long":                          "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.master_chef.latest_period_cake_per_second.uint256_be|short":             "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.master_chef.latest_period_cake_per_second.uint256_be|long":              "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.master_chef.latest_period_end_time.uint256_be|short":                    "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.master_chef.latest_period_end_time.uint256_be|long":                     "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.master_chef.view_reward_per_second.uint256_be|short":                    "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.master_chef.view_reward_per_second.uint256_be|long":                     "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.master_chef.view_end_time.uint256_be|short":                             "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.master_chef.view_end_time.uint256_be|long":                              "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.lm.code_sha256|short":                                                   "PANCAKE_LM_WIRE_DIGEST_WIDTH",
	"PancakeBscLmState|ledger.lm.code_sha256|long":                                                    "PANCAKE_LM_WIRE_DIGEST_WIDTH",
	"PancakeBscLmState|ledger.lm.template_sha256|short":                                               "BSC4_CODE_TEMPLATE",
	"PancakeBscLmState|ledger.lm.template_sha256|long":                                                "BSC4_CODE_TEMPLATE",
	"PancakeBscLmState|ledger.lm.reward_growth_global.uint256_be|short":                               "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.lm.reward_growth_global.uint256_be|long":                                "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.lm.liquidity.uint256_be|short":                                          "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.lm.liquidity.uint256_be|long":                                           "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.lm.ticks[0].liquidity_gross.uint256_be|short":                           "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.lm.ticks[0].liquidity_gross.uint256_be|long":                            "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.lm.ticks[0].liquidity_net|short":                                        "PANCAKE_LM_WIRE_SIGNED_WIDTH",
	"PancakeBscLmState|ledger.lm.ticks[0].liquidity_net|long":                                         "PANCAKE_LM_WIRE_SIGNED_WIDTH",
	"PancakeBscLmState|ledger.lm.ticks[0].reward_growth_outside.uint256_be|short":                     "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.lm.ticks[0].reward_growth_outside.uint256_be|long":                      "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.raw_balance0.uint256_be|short":                                          "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.raw_balance0.uint256_be|long":                                           "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.raw_balance1.uint256_be|short":                                          "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.raw_balance1.uint256_be|long":                                           "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.fee_growth_global0.uint256_be|short":                                    "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.fee_growth_global0.uint256_be|long":                                     "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.fee_growth_global1.uint256_be|short":                                    "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.fee_growth_global1.uint256_be|long":                                     "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.protocol_fees0.uint256_be|short":                                        "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.protocol_fees0.uint256_be|long":                                         "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.protocol_fees1.uint256_be|short":                                        "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.protocol_fees1.uint256_be|long":                                         "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.max_liquidity_per_tick.uint256_be|short":                                "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.max_liquidity_per_tick.uint256_be|long":                                 "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.ticks[0].liquidity_gross.uint256_be|short":                              "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.ticks[0].liquidity_gross.uint256_be|long":                               "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.ticks[0].liquidity_net|short":                                           "PANCAKE_LM_WIRE_SIGNED_WIDTH",
	"PancakeBscLmState|ledger.ticks[0].liquidity_net|long":                                            "PANCAKE_LM_WIRE_SIGNED_WIDTH",
	"PancakeBscLmState|ledger.ticks[0].fee_growth_outside0.uint256_be|short":                          "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.ticks[0].fee_growth_outside0.uint256_be|long":                           "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.ticks[0].fee_growth_outside1.uint256_be|short":                          "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.ticks[0].fee_growth_outside1.uint256_be|long":                           "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.ticks[0].tick_cumulative_outside|short":                                 "PANCAKE_LM_WIRE_SIGNED_WIDTH",
	"PancakeBscLmState|ledger.ticks[0].tick_cumulative_outside|long":                                  "PANCAKE_LM_WIRE_SIGNED_WIDTH",
	"PancakeBscLmState|ledger.ticks[0].seconds_per_liquidity_outside_x128.uint256_be|short":           "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.ticks[0].seconds_per_liquidity_outside_x128.uint256_be|long":            "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.observations[0].tick_cumulative|short":                                  "PANCAKE_LM_WIRE_SIGNED_WIDTH",
	"PancakeBscLmState|ledger.observations[0].tick_cumulative|long":                                   "PANCAKE_LM_WIRE_SIGNED_WIDTH",
	"PancakeBscLmState|ledger.observations[0].seconds_per_liquidity_cumulative_x128.uint256_be|short": "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.observations[0].seconds_per_liquidity_cumulative_x128.uint256_be|long":  "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|ledger.block_hash|short":                                                       "PANCAKE_LM_WIRE_DIGEST_WIDTH",
	"PancakeBscLmState|ledger.block_hash|long":                                                        "PANCAKE_LM_WIRE_DIGEST_WIDTH",
	"PancakeBscLmState|predecessors[0].code_sha256|short":                                             "BSC4_PREDECESSOR_REQUIRED",
	"PancakeBscLmState|predecessors[0].code_sha256|long":                                              "BSC4_PREDECESSOR_REQUIRED",
	"PancakeBscLmState|predecessors[0].template_sha256|short":                                         "BSC4_PREDECESSOR_REQUIRED",
	"PancakeBscLmState|predecessors[0].template_sha256|long":                                          "BSC4_PREDECESSOR_REQUIRED",
	"PancakeBscLmState|predecessors[0].ticks[0].liquidity_gross.uint256_be|short":                     "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|predecessors[0].ticks[0].liquidity_gross.uint256_be|long":                      "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|predecessors[0].ticks[0].liquidity_net|short":                                  "PANCAKE_LM_WIRE_SIGNED_WIDTH",
	"PancakeBscLmState|predecessors[0].ticks[0].liquidity_net|long":                                   "PANCAKE_LM_WIRE_SIGNED_WIDTH",
	"PancakeBscLmState|predecessors[0].ticks[0].reward_growth_outside.uint256_be|short":               "UINT256_REQUIRES_32_BE_BYTES",
	"PancakeBscLmState|predecessors[0].ticks[0].reward_growth_outside.uint256_be|long":                "UINT256_REQUIRES_32_BE_BYTES",
}

func TestCWProtoreflectClearTable(t *testing.T) {
	seen := make(map[string]bool)
	for _, x := range cwLegalFieldMessages() {
		var paths []string
		cwWalkFieldPaths(x.msg.ProtoReflect(), "", &paths)
		for _, path := range paths {
			expect, ok := cwClearExpected[x.name+"|"+path]
			if !ok {
				t.Fatalf("missing literal clear expectation for %s.%s", x.name, path)
			}
			key := x.name + "|" + path
			seen[key] = true
			if expect == "ACCEPT" && strings.TrimSpace(cwClearAcceptReason[key]) == "" {
				t.Fatalf("missing acceptance reason for %s.%s", x.name, path)
			}
			m := proto.Clone(x.msg)
			parent, fd, ok := cwLocate(m.ProtoReflect(), path)
			if !ok {
				t.Fatalf("cannot locate %s.%s", x.name, path)
			}
			parent.Clear(fd)
			got := cwErrText(x.decode(m))
			if got != expect {
				t.Fatalf("%s.%s clear: want %s got %s", x.name, path, expect, got)
			}
		}
	}
	if len(seen) != len(cwClearExpected) {
		t.Fatalf("clear expectation table has %d entries, exercised %d", len(cwClearExpected), len(seen))
	}
	for key := range cwClearAcceptReason {
		if expect, ok := cwClearExpected[key]; !ok || expect != "ACCEPT" {
			t.Fatalf("extra clear acceptance reason for %s", key)
		}
	}
}

func TestCWProtoreflectByteTable(t *testing.T) {
	seen := make(map[string]bool)
	for _, x := range cwLegalFieldMessages() {
		var paths []string
		cwBytePaths(x.msg.ProtoReflect(), "", &paths)
		for _, path := range paths {
			baseParent, baseFD, ok := cwLocate(x.msg.ProtoReflect(), path)
			if !ok {
				t.Fatalf("cannot locate source bytes field %s.%s", x.name, path)
			}
			base := append([]byte(nil), baseParent.Get(baseFD).Bytes()...)
			short := []byte{1}
			if len(base) > 0 {
				short = append([]byte(nil), base[:1]...)
			}
			long := append(append([]byte(nil), base...), 0)
			for _, mutation := range []struct {
				kind string
				data []byte
			}{
				{kind: "short", data: short},
				{kind: "long", data: long},
			} {
				key := x.name + "|" + path + "|" + mutation.kind
				expect, exists := cwByteExpected[key]
				if !exists {
					t.Fatalf("missing literal byte expectation for %s", key)
				}
				seen[key] = true
				m := proto.Clone(x.msg)
				if !cwSetBytePath(m.ProtoReflect(), path, mutation.data) {
					t.Fatalf("cannot set bytes field %s.%s", x.name, path)
				}
				got := cwErrText(x.decode(m))
				if got != expect {
					t.Fatalf("%s: want %s got %s", key, expect, got)
				}
				if expect == "ACCEPT" {
					t.Fatalf("byte width mutation unexpectedly accepted at %s", key)
				}
			}
		}
	}
	if len(seen) != len(cwByteExpected) {
		t.Fatalf("byte expectation table has %d entries, exercised %d", len(cwByteExpected), len(seen))
	}
}

func cwBytePaths(m protoreflect.Message, prefix string, out *[]string) {
	fs := m.Descriptor().Fields()
	for i := 0; i < fs.Len(); i++ {
		fd := fs.Get(i)
		path := prefix + string(fd.Name())
		if fd.Kind() == protoreflect.BytesKind {
			*out = append(*out, path)
			continue
		}
		if fd.IsList() && fd.Message() != nil && m.Get(fd).List().Len() > 0 {
			cwBytePaths(m.Get(fd).List().Get(0).Message(), path+"[0].", out)
		} else if fd.Message() != nil && m.Has(fd) {
			cwBytePaths(m.Get(fd).Message(), path+".", out)
		}
	}
}
func cwSetBytePath(m protoreflect.Message, path string, b []byte) (ok bool) {
	p, fd, ok := cwLocate(m, path)
	if !ok || fd.Kind() != protoreflect.BytesKind {
		return false
	}
	defer func() {
		if recover() != nil {
			ok = false
		}
	}()
	p.Set(fd, protoreflect.ValueOfBytes(b))
	return true
}
