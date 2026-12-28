package evm

// Independent random-state oracles for the PancakeSwap V3 LM readers.  The
// state below is deliberately a logical model.  It is encoded into ABI words
// by this file and then decoded by the production readers.

import (
	"bytes"
	"context"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math/big"
	"math/rand"
	"net/http"
	"reflect"
	"sort"
	"strings"
	"sync"
	"testing"
	"time"

	"golang.org/x/crypto/sha3"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

var pancakeRandomFixtureMu sync.Mutex
var pancakeRandomRegularFixture *pancakeFile
var pancakeRandomBSCFixture *bsc4File

func pancakeRandomCachedOriginal(t *testing.T) pancakeFile {
	pancakeRandomFixtureMu.Lock()
	defer pancakeRandomFixtureMu.Unlock()
	if pancakeRandomRegularFixture == nil {
		v := pancakeOriginal(t)
		pancakeRandomRegularFixture = &v
	}
	return *pancakeRandomRegularFixture
}

func pancakeRandomCachedBSCOriginal(t *testing.T) bsc4File {
	pancakeRandomFixtureMu.Lock()
	defer pancakeRandomFixtureMu.Unlock()
	if pancakeRandomBSCFixture == nil {
		v := bsc4Original(t)
		pancakeRandomBSCFixture = &v
	}
	return *pancakeRandomBSCFixture
}

type pancakeRandomTick struct {
	tick                                      int32
	gross, net                                *big.Int
	fee0, fee1, tickCumulative, secondsPerLiq *big.Int
	secondsOutside                            *big.Int
	initialized                               bool
	lmGross, lmNet, lmReward                  *big.Int
}

type pancakeRandomObservation struct {
	blockTimestamp, tickCumulative, secondsPerLiq *big.Int
	initialized                                   bool
}

type pancakeRandomState struct {
	cfg          config.PoolConfig
	bsc          bool
	block        domain.BlockRef
	anchor       map[string]any
	codes        map[string]string
	pool         string
	token0       string
	token1       string
	factory      string
	poolDeployer string
	lm           string
	chef         string
	cake         string
	weth         string
	position     string
	predecessors [3]string

	spacing        int32
	sqrtPrice      *big.Int
	tick           int32
	liquidity      *big.Int
	feeProtocol    uint32
	obsIndex       uint32
	obsCardinality uint32
	obsNext        uint32
	unlocked       bool
	tickWords      map[int32]*big.Int
	ticks          []pancakeRandomTick
	observations   []pancakeRandomObservation

	rawBalance0, rawBalance1               *big.Int
	feeGrowth0, feeGrowth1                 *big.Int
	protocolFees0, protocolFees1           *big.Int
	maxLiquidityPerTick                    *big.Int
	rewardGrowthGlobal, lmLiquidity        *big.Int
	lastRewardTimestamp                    uint32
	poolPid, poolAlloc, totalAlloc         *big.Int
	latestCakePerSecond, latestEnd         *big.Int
	viewRewardPerSecond, viewEnd           *big.Int
	poolInfoLastReward, poolInfoLastUpdate *big.Int
	masterChefPoolFee                      uint32

	initialization bool
	flags          []bool
	predTicks      [3][]pancakeRandomTick
	predFlags      [3][]bool

	// bad is used only by the strict fake node for negative examples.
	bad       string
	mutations map[string]string
	multicall bool
}

func pancakeRandomSelector(signature string) string {
	h := sha3.NewLegacyKeccak256()
	_, _ = h.Write([]byte(signature))
	return "0x" + hex.EncodeToString(h.Sum(nil)[:4])
}

func pancakeRandomWord(n *big.Int) string {
	b := make([]byte, 32)
	if n != nil {
		n.FillBytes(b)
	}
	return hex.EncodeToString(b)
}

func pancakeRandomWordBytes(n *big.Int) []byte {
	b, _ := hex.DecodeString(pancakeRandomWord(n))
	return b
}

func pancakeRandomSignedWord(n *big.Int) string {
	v := new(big.Int)
	if n != nil {
		v.Set(n)
	}
	if v.Sign() < 0 {
		v.Add(v, new(big.Int).Lsh(big.NewInt(1), 256))
	}
	return pancakeRandomWord(v)
}

func pancakeRandomAddrWord(address string) string {
	return strings.Repeat("0", 24) + strings.TrimPrefix(strings.ToLower(address), "0x")
}

func pancakeRandomWords(words ...string) string { return "0x" + strings.Join(words, "") }

func pancakeRandomAmount(n *big.Int) domain.Amount { return domain.Amount(n.String()) }

func pancakeRandomMax(bits uint) *big.Int {
	return new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), bits), big.NewInt(1))
}

func pancakeRandomRandBits(r *rand.Rand, bits int) *big.Int {
	if bits <= 0 {
		return new(big.Int)
	}
	b := make([]byte, (bits+7)/8)
	_, _ = r.Read(b)
	n := new(big.Int).SetBytes(b)
	if extra := len(b)*8 - bits; extra > 0 {
		n.Rsh(n, uint(extra))
	}
	return n
}

func pancakeRandomSmall(r *rand.Rand, maximum *big.Int) *big.Int {
	if maximum.Sign() <= 0 {
		return new(big.Int)
	}
	n := pancakeRandomRandBits(r, maximum.BitLen())
	n.Mod(n, maximum)
	return n
}

// This is a test-local implementation of TickMath.  It intentionally does
// not call domain.SqrtRatioAtTick or any other production arithmetic helper.
func pancakeRandomSqrtRatioAtTick(tick int32) *big.Int {
	consts := []string{"fffcb933bd6fad37aa2d162d1a594001", "fff97272373d413259a46990580e213a", "fff2e50f5f656932ef12357cf3c7fdcc", "ffe5caca7e10e4e61c3624eaa0941cd0", "ffcb9843d60f6159c9db58835c926644", "ff973b41fa98c081472e6896dfb254c0", "ff2ea16466c96a3843ec78b326b52861", "fe5dee046a99a2a811c461f1969c3053", "fcbe86c7900a88aedcffc83b479aa3a4", "f987a7253ac413176f2b074cf7815e54", "f3392b0822b70005940c7a398e4b70f3", "e7159475a2c29b7443b29c7fa6e889d9", "d097f3bdfd2022b8845ad8f792aa5825", "a9f746462d870fdf8a65dc1f90e061e5", "70d869a156d2a1b890bb3df62baf32f7", "31be135f97d08fd981231505542fcfa6", "9aa508b5b7a84e1c677de54f3e99bc9", "5d6af8dedb81196699c329225ee604", "2216e584f5fa1ea926041bedfe98", "48a170391f7dc42444e8fa2"}
	abs := tick
	if abs < 0 {
		abs = -abs
	}
	ratio := new(big.Int).Lsh(big.NewInt(1), 128)
	for i, text := range consts {
		if uint32(abs)&(1<<i) == 0 {
			continue
		}
		factor, _ := new(big.Int).SetString(text, 16)
		ratio.Rsh(new(big.Int).Mul(ratio, factor), 128)
	}
	if tick > 0 {
		ratio.Quo(new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 256), big.NewInt(1)), ratio)
	}
	mask := new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 32), big.NewInt(1))
	rem := new(big.Int).And(new(big.Int).Set(ratio), mask)
	ratio.Rsh(ratio, 32)
	if rem.Sign() != 0 {
		ratio.Add(ratio, big.NewInt(1))
	}
	return ratio
}

func pancakeRandomWordPosition(tick, spacing int32) int32 {
	index := tick / spacing
	if tick < 0 && tick%spacing != 0 {
		index--
	}
	if index < 0 && index%256 != 0 {
		return index/256 - 1
	}
	return index / 256
}

func pancakeRandomMaxLiquidity(spacing int32) *big.Int {
	minTick, maxTick := int32(-887272), int32(887272)
	lo, hi := minTick/spacing, maxTick/spacing
	count := int64(hi-lo) + 1
	return new(big.Int).Quo(pancakeRandomMax(128), big.NewInt(count))
}

func pancakeRandomCloneCodes(data any) map[string]string {
	result := map[string]string{}
	v := reflect.ValueOf(data)
	for _, key := range v.MapKeys() {
		entry := v.MapIndex(key)
		result[strings.ToLower(entry.FieldByName("Address").String())] = entry.FieldByName("Code").String()
	}
	return result
}

func pancakeRandomSignedDecimal(text string) *big.Int {
	n, ok := new(big.Int).SetString(text, 10)
	if !ok {
		return new(big.Int)
	}
	return n
}

func pancakeRandomConfig(p config.PoolConfig) *config.PancakeLmConfig {
	if p.PancakeLm != nil {
		return p.PancakeLm
	}
	if p.PancakeBscLm != nil {
		return &p.PancakeBscLm.Ledger
	}
	return nil
}

func pancakeRandomStateFromPool(pool domain.Pool, cfg config.PoolConfig, codes map[string]string, bsc bool, reads []struct{ To, Data, Result string }) *pancakeRandomState {
	s := &pancakeRandomState{cfg: cfg, bsc: bsc, codes: codes, pool: pool.PoolID, token0: pool.Token0, token1: pool.Token1, tickWords: map[int32]*big.Int{}, mutations: map[string]string{}}
	var ledger *domain.PancakeLmState
	if bsc {
		copy := pool.PancakeBscLm.Ledger.Clone()
		ledger = &copy
	} else {
		copy := pool.PancakeLm.Clone()
		ledger = &copy
	}
	s.block = domain.BlockRef{ChainKey: pool.ChainKey, Number: ledger.BlockNumber, Hash: ledger.BlockHash, ParentHash: "0x" + strings.Repeat("c6", 32), TimestampMS: ledger.Timestamp * 1000}
	s.anchor = map[string]any{"blockHash": s.block.Hash, "requireCanonical": true}
	s.factory, s.lm, s.chef = ledger.Core.Factory, ledger.Lm.Address, ledger.MasterChef.Address
	s.poolDeployer = "0xcfeb869f69431e42cdb54a4f4f105c19c080a601"
	s.cake, s.weth, s.position = ledger.MasterChef.Cake, ledger.MasterChef.Weth, ledger.MasterChef.PositionManager
	s.spacing, s.sqrtPrice, s.tick = ledger.Core.TickSpacing, ledger.Core.SqrtPriceX96.Big(), ledger.Core.Tick
	s.liquidity = ledger.Core.Liquidity.Big()
	s.feeProtocol, s.obsIndex, s.obsCardinality, s.obsNext, s.unlocked = ledger.FeeProtocol, ledger.ObservationIndex, ledger.ObservationCardinality, ledger.ObservationCardinalityNext, ledger.Unlocked
	for _, word := range ledger.Core.TickWords {
		s.tickWords[word.WordPos] = word.Bitmap.Big()
	}
	s.maxLiquidityPerTick = ledger.MaxLiquidityPerTick.Big()
	s.rawBalance0, s.rawBalance1 = ledger.RawBalance0.Big(), ledger.RawBalance1.Big()
	s.feeGrowth0, s.feeGrowth1 = ledger.FeeGrowthGlobal0.Big(), ledger.FeeGrowthGlobal1.Big()
	s.protocolFees0, s.protocolFees1 = ledger.ProtocolFees0.Big(), ledger.ProtocolFees1.Big()
	s.rewardGrowthGlobal, s.lmLiquidity = ledger.Lm.RewardGrowthGlobal.Big(), ledger.Lm.Liquidity.Big()
	s.lastRewardTimestamp = ledger.Lm.LastRewardTimestamp
	s.poolPid, s.poolAlloc, s.totalAlloc = ledger.MasterChef.PoolPid.Big(), ledger.MasterChef.PoolAllocPoint.Big(), ledger.MasterChef.TotalAllocPoint.Big()
	s.latestCakePerSecond, s.latestEnd = ledger.MasterChef.LatestPeriodCakePerSecond.Big(), ledger.MasterChef.LatestPeriodEndTime.Big()
	s.viewRewardPerSecond, s.viewEnd = ledger.MasterChef.ViewRewardPerSecond.Big(), ledger.MasterChef.ViewEndTime.Big()
	s.masterChefPoolFee = ledger.MasterChef.PoolFee
	s.ticks = make([]pancakeRandomTick, len(ledger.Core.Ticks))
	for i, tick := range ledger.Core.Ticks {
		lmTick := ledger.Lm.Ticks[i]
		core := ledger.Ticks[i]
		s.ticks[i] = pancakeRandomTick{tick: tick.Tick, gross: tick.LiquidityGross.Big(), net: pancakeRandomSignedDecimal(tick.LiquidityNet), fee0: core.FeeGrowthOutside0.Big(), fee1: core.FeeGrowthOutside1.Big(), tickCumulative: pancakeRandomSignedDecimal(core.TickCumulativeOutside), secondsPerLiq: core.SecondsPerLiquidityOutsideX128.Big(), secondsOutside: new(big.Int).SetUint64(uint64(core.SecondsOutside)), initialized: core.Initialized, lmGross: lmTick.LiquidityGross.Big(), lmNet: pancakeRandomSignedDecimal(lmTick.LiquidityNet), lmReward: lmTick.RewardGrowthOutside.Big()}
	}
	s.observations = make([]pancakeRandomObservation, len(ledger.Observations))
	for i, o := range ledger.Observations {
		s.observations[i] = pancakeRandomObservation{blockTimestamp: new(big.Int).SetUint64(uint64(o.BlockTimestamp)), tickCumulative: pancakeRandomSignedDecimal(o.TickCumulative), secondsPerLiq: o.SecondsPerLiquidityCumulativeX128.Big(), initialized: o.Initialized}
	}
	if bsc {
		b := pool.PancakeBscLm
		s.initialization, s.flags = b.Initialization, make([]bool, len(b.Flags))
		for i := range b.Flags {
			s.flags[i] = b.Flags[i].Migrated
		}
		for generation, pred := range b.Predecessors {
			s.predecessors[generation] = pred.Address
			s.predTicks[generation] = make([]pancakeRandomTick, len(pred.Ticks))
			for i, tick := range pred.Ticks {
				s.predTicks[generation][i] = pancakeRandomTick{tick: tick.Tick, lmGross: tick.LiquidityGross.Big(), lmNet: pancakeRandomSignedDecimal(tick.LiquidityNet), lmReward: tick.RewardGrowthOutside.Big()}
			}
			s.predFlags[generation] = make([]bool, len(pred.Flags))
			for i := range pred.Flags {
				s.predFlags[generation][i] = pred.Flags[i].Migrated
			}
		}
	}
	for _, read := range reads {
		if strings.HasPrefix(strings.ToLower(read.Data), pancakeRandomSelector("poolInfo(uint256)")) && len(read.Result) == 2+7*64 {
			raw, _ := hex.DecodeString(read.Result[2:])
			s.poolInfoLastReward = new(big.Int).SetBytes(raw[5*32 : 6*32])
			s.poolInfoLastUpdate = new(big.Int).SetBytes(raw[6*32 : 7*32])
		}
	}
	if s.poolInfoLastReward == nil {
		s.poolInfoLastReward = new(big.Int)
		s.poolInfoLastUpdate = new(big.Int)
	}
	return s
}

func pancakeRandomPut(out map[string]string, to, signature, args, result string) {
	key := strings.ToLower(to) + ":" + strings.ToLower(pancakeRandomSelector(signature)+args)
	if old, ok := out[key]; ok && old != result {
		panic("conflicting oracle getter " + key)
	}
	out[key] = result
}

func pancakeRandomEncode(s *pancakeRandomState) map[string]string {
	out := map[string]string{}
	pool, lm, chef := s.pool, s.lm, s.chef
	word := func(n *big.Int) string { return pancakeRandomWord(n) }
	addr := func(a string) string { return pancakeRandomAddrWord(a) }
	word0 := func(n uint64) string { return word(new(big.Int).SetUint64(n)) }
	pancakeRandomPut(out, pool, "token0()", "", "0x"+addr(s.token0))
	pancakeRandomPut(out, pool, "token1()", "", "0x"+addr(s.token1))
	pancakeRandomPut(out, pool, "factory()", "", "0x"+addr(s.factory))
	pancakeRandomPut(out, pool, "fee()", "", "0x"+word0(uint64(s.cfg.FeeNumerator)))
	pancakeRandomPut(out, pool, "tickSpacing()", "", "0x"+pancakeRandomSignedWord(new(big.Int).SetInt64(int64(s.spacing))))
	slot := []string{word(s.sqrtPrice), pancakeRandomSignedWord(new(big.Int).SetInt64(int64(s.tick))), word0(uint64(s.obsIndex)), word0(uint64(s.obsCardinality)), word0(uint64(s.obsNext)), word0(uint64(s.feeProtocol)), word0(boolWord(s.unlocked))}
	pancakeRandomPut(out, pool, "slot0()", "", pancakeRandomWords(slot...))
	pancakeRandomPut(out, pool, "liquidity()", "", "0x"+word(s.liquidity))
	positions := make([]int, 0, len(s.tickWords))
	for pos := range s.tickWords {
		positions = append(positions, int(pos))
	}
	sort.Ints(positions)
	for _, raw := range positions {
		pos := int32(raw)
		pancakeRandomPut(out, pool, "tickBitmap(int16)", pancakeRandomSignedWord(new(big.Int).SetInt64(int64(pos))), "0x"+word(s.tickWords[pos]))
	}
	pancakeRandomPut(out, pool, "lmPool()", "", "0x"+addr(lm))
	pancakeRandomPut(out, s.factory, "getPool(address,address,uint24)", addr(s.token0)+addr(s.token1)+word0(s.cfg.FeeNumerator), "0x"+addr(pool))
	pancakeRandomPut(out, s.factory, "poolDeployer()", "", "0x"+addr(s.poolDeployer))
	pancakeRandomPut(out, lm, "pool()", "", "0x"+addr(pool))
	pancakeRandomPut(out, lm, "masterChef()", "", "0x"+addr(chef))
	pancakeRandomPut(out, lm, "rewardGrowthGlobalX128()", "", "0x"+word(s.rewardGrowthGlobal))
	pancakeRandomPut(out, lm, "lmLiquidity()", "", "0x"+word(s.lmLiquidity))
	pancakeRandomPut(out, lm, "lastRewardTimestamp()", "", "0x"+word0(uint64(s.lastRewardTimestamp)))
	pancakeRandomPut(out, chef, "CAKE()", "", "0x"+addr(s.cake))
	pancakeRandomPut(out, chef, "WETH()", "", "0x"+addr(s.weth))
	pancakeRandomPut(out, chef, "nonfungiblePositionManager()", "", "0x"+addr(s.position))
	pancakeRandomPut(out, chef, "v3PoolAddressPid(address)", addr(pool), "0x"+word(s.poolPid))
	pancakeRandomPut(out, chef, "totalAllocPoint()", "", "0x"+word(s.totalAlloc))
	pancakeRandomPut(out, chef, "latestPeriodCakePerSecond()", "", "0x"+word(s.latestCakePerSecond))
	pancakeRandomPut(out, chef, "latestPeriodEndTime()", "", "0x"+word(s.latestEnd))
	info := []string{word(s.poolAlloc), addr(pool), addr(s.token0), addr(s.token1), word0(uint64(s.masterChefPoolFee)), word(s.poolInfoLastReward), word(s.poolInfoLastUpdate)}
	pancakeRandomPut(out, chef, "poolInfo(uint256)", word(s.poolPid), pancakeRandomWords(info...))
	pancakeRandomPut(out, chef, "getLatestPeriodInfo(address)", addr(pool), pancakeRandomWords(word(s.viewRewardPerSecond), word(s.viewEnd)))
	pancakeRandomPut(out, s.token0, "balanceOf(address)", addr(pool), "0x"+word(s.rawBalance0))
	pancakeRandomPut(out, s.token1, "balanceOf(address)", addr(pool), "0x"+word(s.rawBalance1))
	pancakeRandomPut(out, pool, "feeGrowthGlobal0X128()", "", "0x"+word(s.feeGrowth0))
	pancakeRandomPut(out, pool, "feeGrowthGlobal1X128()", "", "0x"+word(s.feeGrowth1))
	pancakeRandomPut(out, pool, "protocolFees()", "", pancakeRandomWords(word(s.protocolFees0), word(s.protocolFees1)))
	pancakeRandomPut(out, pool, "maxLiquidityPerTick()", "", "0x"+word(s.maxLiquidityPerTick))
	for i, tick := range s.ticks {
		arg := pancakeRandomSignedWord(new(big.Int).SetInt64(int64(tick.tick)))
		core := []string{word(tick.gross), pancakeRandomSignedWord(tick.net), word(tick.fee0), word(tick.fee1), pancakeRandomSignedWord(tick.tickCumulative), word(tick.secondsPerLiq), word(tick.secondsOutside), word(new(big.Int).SetUint64(boolWord(tick.initialized)))}
		pancakeRandomPut(out, pool, "ticks(int24)", arg, pancakeRandomWords(core...))
		lmRow := []string{word(tick.lmGross), pancakeRandomSignedWord(tick.lmNet), word(tick.lmReward)}
		pancakeRandomPut(out, lm, "lmTicks(int24)", arg, pancakeRandomWords(lmRow...))
		for generation := 0; generation < 3 && s.bsc; generation++ {
			pred := s.predecessors[generation]
			if generation == 0 || generation == 1 || generation == 2 {
				pt := s.predTicks[generation][i]
				pancakeRandomPut(out, pred, "lmTicks(int24)", arg, pancakeRandomWords(word(pt.lmGross), pancakeRandomSignedWord(pt.lmNet), word(pt.lmReward)))
			}
		}
	}
	for i, obs := range s.observations {
		row := []string{word(obs.blockTimestamp), pancakeRandomSignedWord(obs.tickCumulative), word(obs.secondsPerLiq), word(new(big.Int).SetUint64(boolWord(obs.initialized)))}
		pancakeRandomPut(out, pool, "observations(uint256)", word0(uint64(i)), pancakeRandomWords(row...))
	}
	if s.bsc {
		pancakeRandomPut(out, lm, "initialization()", "", "0x"+word0(boolWord(s.initialization)))
		pancakeRandomPut(out, lm, "firstLMPool()", "", "0x"+addr(s.predecessors[0]))
		pancakeRandomPut(out, lm, "secondLMPool()", "", "0x"+addr(s.predecessors[1]))
		pancakeRandomPut(out, lm, "thirdLMPool()", "", "0x"+addr(s.predecessors[2]))
		for i, tick := range s.ticks {
			arg := pancakeRandomSignedWord(new(big.Int).SetInt64(int64(tick.tick)))
			pancakeRandomPut(out, lm, "lmTicksFlag(int24)", arg, "0x"+word0(boolWord(s.flags[i])))
		}
		for generation, pred := range s.predecessors {
			if generation == 0 {
				pancakeRandomPut(out, pred, "pool()", "", "0x"+addr(pool))
				pancakeRandomPut(out, pred, "masterChef()", "", "0x"+addr(chef))
			} else if generation == 1 {
				pancakeRandomPut(out, pred, "pool()", "", "0x"+addr(pool))
				pancakeRandomPut(out, pred, "masterChef()", "", "0x"+addr(chef))
				pancakeRandomPut(out, pred, "OldLMPool()", "", "0x"+addr(s.predecessors[0]))
			} else {
				pancakeRandomPut(out, pred, "pool()", "", "0x"+addr(pool))
				pancakeRandomPut(out, pred, "masterChef()", "", "0x"+addr(chef))
				pancakeRandomPut(out, pred, "firstLMPool()", "", "0x"+addr(s.predecessors[0]))
				pancakeRandomPut(out, pred, "secondLMPool()", "", "0x"+addr(s.predecessors[1]))
			}
			for i, tick := range s.predTicks[generation] {
				arg := pancakeRandomSignedWord(new(big.Int).SetInt64(int64(tick.tick)))
				pancakeRandomPut(out, pred, "lmTicks(int24)", arg, pancakeRandomWords(word(tick.lmGross), pancakeRandomSignedWord(tick.lmNet), word(tick.lmReward)))
				if generation != 0 {
					pancakeRandomPut(out, pred, "lmTicksFlag(int24)", arg, "0x"+word0(boolWord(s.predFlags[generation][i])))
				}
			}
		}
	}
	return out
}

func boolWord(v bool) uint64 {
	if v {
		return 1
	}
	return 0
}

func pancakeRandomExpected(s *pancakeRandomState) domain.Pool {
	core := &domain.V3State{FeeProtocol: s.feeProtocol, SqrtPriceX96: pancakeRandomAmount(s.sqrtPrice), Tick: s.tick, Liquidity: pancakeRandomAmount(s.liquidity), TickSpacing: s.spacing, Factory: s.factory, FactoryCodeSHA256: pancakeRandomConfig(s.cfg).ExpectedFactoryCodeSHA256, CodeSHA256: pancakeRandomConfig(s.cfg).ExpectedCodeSHA256, MaxSteps: pancakeRandomConfig(s.cfg).MaxSteps, TickWords: []domain.V3BitmapWord{}, Ticks: []domain.V3Tick{}}
	positions := make([]int, 0, len(s.tickWords))
	for pos := range s.tickWords {
		positions = append(positions, int(pos))
	}
	sort.Ints(positions)
	for _, raw := range positions {
		pos := int32(raw)
		core.TickWords = append(core.TickWords, domain.V3BitmapWord{WordPos: pos, Bitmap: pancakeRandomAmount(s.tickWords[pos])})
	}
	ledgerTicks := make([]domain.PancakeLedgerTick, 0, len(s.ticks))
	lmTicks := make([]domain.PancakeLmTick, 0, len(s.ticks))
	for _, tick := range s.ticks {
		core.Ticks = append(core.Ticks, domain.V3Tick{Tick: tick.tick, LiquidityGross: pancakeRandomAmount(tick.gross), LiquidityNet: tick.net.String()})
		ledgerTicks = append(ledgerTicks, domain.PancakeLedgerTick{Tick: tick.tick, LiquidityGross: pancakeRandomAmount(tick.gross), LiquidityNet: tick.net.String(), FeeGrowthOutside0: pancakeRandomAmount(tick.fee0), FeeGrowthOutside1: pancakeRandomAmount(tick.fee1), TickCumulativeOutside: tick.tickCumulative.String(), SecondsPerLiquidityOutsideX128: pancakeRandomAmount(tick.secondsPerLiq), SecondsOutside: uint32(tick.secondsOutside.Uint64()), Initialized: tick.initialized})
		lmTicks = append(lmTicks, domain.PancakeLmTick{Tick: tick.tick, LiquidityGross: pancakeRandomAmount(tick.lmGross), LiquidityNet: tick.lmNet.String(), RewardGrowthOutside: pancakeRandomAmount(tick.lmReward)})
	}
	observations := make([]domain.PancakeObservation, 0, len(s.observations))
	for _, obs := range s.observations {
		observations = append(observations, domain.PancakeObservation{BlockTimestamp: uint32(obs.blockTimestamp.Uint64()), TickCumulative: obs.tickCumulative.String(), SecondsPerLiquidityCumulativeX128: pancakeRandomAmount(obs.secondsPerLiq), Initialized: obs.initialized})
	}
	pc := pancakeRandomConfig(s.cfg)
	chefTemplate, lmTemplate, poolTemplate, factoryTemplate := domain.PancakeChefTemplate, domain.PancakeLmTemplate, domain.PancakePoolTemplate, domain.PancakeFactoryTemplate
	if s.bsc {
		chefTemplate, lmTemplate, poolTemplate, factoryTemplate = domain.BscChefTemplate, domain.BscLmTemplate, domain.BscPoolTemplate, domain.BscFactoryTemplate
	}
	chef := domain.PancakeMasterChef{Address: s.chef, CodeSHA256: pc.ExpectedMasterChefCodeSHA256, TemplateSHA256: chefTemplate, Cake: s.cake, Weth: s.weth, PositionManager: s.position, PoolPid: pancakeRandomAmount(s.poolPid), PoolAddress: s.pool, PoolToken0: s.token0, PoolToken1: s.token1, PoolFee: s.masterChefPoolFee, PoolAllocPoint: pancakeRandomAmount(s.poolAlloc), TotalAllocPoint: pancakeRandomAmount(s.totalAlloc), LatestPeriodCakePerSecond: pancakeRandomAmount(s.latestCakePerSecond), LatestPeriodEndTime: pancakeRandomAmount(s.latestEnd), ViewRewardPerSecond: pancakeRandomAmount(s.viewRewardPerSecond), ViewEndTime: pancakeRandomAmount(s.viewEnd)}
	lm := domain.PancakeLm{Address: s.lm, CodeSHA256: pc.ExpectedLmPoolCodeSHA256, TemplateSHA256: lmTemplate, Pool: s.pool, MasterChef: s.chef, RewardGrowthGlobal: pancakeRandomAmount(s.rewardGrowthGlobal), Liquidity: pancakeRandomAmount(s.lmLiquidity), LastRewardTimestamp: s.lastRewardTimestamp, Ticks: lmTicks}
	ledger := domain.PancakeLmState{Core: core, Tick: s.tick, FeeProtocol: s.feeProtocol, PoolTemplateSHA256: poolTemplate, FactoryTemplateSHA256: factoryTemplate, Token0CodeSHA256: pc.ExpectedToken0CodeSHA256, Token1CodeSHA256: pc.ExpectedToken1CodeSHA256, FactoryRegistered: true, MasterChef: chef, Lm: lm, RawBalance0: pancakeRandomAmount(s.rawBalance0), RawBalance1: pancakeRandomAmount(s.rawBalance1), FeeGrowthGlobal0: pancakeRandomAmount(s.feeGrowth0), FeeGrowthGlobal1: pancakeRandomAmount(s.feeGrowth1), ProtocolFees0: pancakeRandomAmount(s.protocolFees0), ProtocolFees1: pancakeRandomAmount(s.protocolFees1), MaxLiquidityPerTick: pancakeRandomAmount(s.maxLiquidityPerTick), ObservationIndex: s.obsIndex, ObservationCardinality: s.obsCardinality, ObservationCardinalityNext: s.obsNext, Unlocked: s.unlocked, Ticks: ledgerTicks, Observations: observations, BlockHash: s.block.Hash, BlockNumber: s.block.Number, Timestamp: s.block.TimestampMS / 1000, MaxObservations: pc.MaxObservations}
	if !s.bsc {
		return domain.Pool{PancakeLm: &ledger, ChainKey: s.block.ChainKey, PoolID: s.pool, Protocol: domain.PancakeLmProtocol, Token0: s.token0, Token1: s.token1, Reserve0: "0", Reserve1: "0", FeeNumerator: s.cfg.FeeNumerator, FeeDenominator: 1000000, AdapterVersion: domain.PancakeLmAdapter, TokenBehavior: "standard"}
	}
	state := &domain.PancakeBscLmState{Ledger: ledger, Initialization: s.initialization}
	state.Flags = make([]domain.PancakeBscLmFlag, len(s.flags))
	for i, flag := range s.flags {
		state.Flags[i] = domain.PancakeBscLmFlag{Tick: s.ticks[i].tick, Migrated: flag}
	}
	for generation, address := range s.predecessors {
		row := domain.PancakeBscLmPredecessor{Address: address, CodeSHA256: s.cfg.PancakeBscLm.Predecessors[generation].CodeSHA256, TemplateSHA256: domain.BscPredecessorTemplates[generation], Flags: []domain.PancakeBscLmFlag{}}
		for _, tick := range s.predTicks[generation] {
			row.Ticks = append(row.Ticks, domain.PancakeLmTick{Tick: tick.tick, LiquidityGross: pancakeRandomAmount(tick.lmGross), LiquidityNet: tick.lmNet.String(), RewardGrowthOutside: pancakeRandomAmount(tick.lmReward)})
		}
		if generation != 0 {
			for i, flag := range s.predFlags[generation] {
				row.Flags = append(row.Flags, domain.PancakeBscLmFlag{Tick: s.ticks[i].tick, Migrated: flag})
			}
		}
		state.Predecessors = append(state.Predecessors, row)
	}
	return domain.Pool{PancakeBscLm: state, ChainKey: s.block.ChainKey, PoolID: s.pool, Protocol: domain.PancakeBscLmProtocol, Token0: s.token0, Token1: s.token1, Reserve0: "0", Reserve1: "0", FeeNumerator: s.cfg.FeeNumerator, FeeDenominator: 1000000, AdapterVersion: domain.PancakeBscLmAdapter, TokenBehavior: "standard"}
}

func pancakeRandomGenerate(r *rand.Rand, base config.PoolConfig, codes map[string]string, bsc bool, index int) *pancakeRandomState {
	pc := pancakeRandomConfig(base)
	s := &pancakeRandomState{cfg: base, bsc: bsc, codes: codes, pool: base.ID, token0: base.Token0, token1: base.Token1, factory: pc.ExpectedFactory, lm: pc.ExpectedLmPool, chef: pc.ExpectedMasterChef, cake: pc.ExpectedCake, weth: pc.ExpectedWeth, position: pc.ExpectedPositionManager, spacing: 10, tickWords: map[int32]*big.Int{}, mutations: map[string]string{}}
	s.poolDeployer = "0xcfeb869f69431e42cdb54a4f4f105c19c080a601"
	if bsc {
		for i, pred := range base.PancakeBscLm.Predecessors {
			s.predecessors[i] = pred.Address
		}
	}
	center := int32(r.Intn(81) - 40)
	remainder := int32(32 + r.Intn(160))
	s.tick = (center*256 + remainder) * s.spacing
	// Keep the price inside the tick interval while exercising both exact
	// boundaries and interior values.  This is calculated independently from
	// production validation.
	loPrice := pancakeRandomSqrtRatioAtTick(s.tick)
	hiPrice := pancakeRandomSqrtRatioAtTick(s.tick + 1)
	if index%10 == 0 {
		s.sqrtPrice = new(big.Int).Set(loPrice)
	} else {
		span := new(big.Int).Sub(hiPrice, loPrice)
		if span.Sign() <= 0 {
			s.sqrtPrice = new(big.Int).Set(loPrice)
		} else {
			delta := pancakeRandomSmall(r, span)
			s.sqrtPrice = new(big.Int).Add(loPrice, delta)
		}
	}
	maxGross := pancakeRandomMaxLiquidity(s.spacing)
	g1, g2 := pancakeRandomSmall(r, maxGross), pancakeRandomSmall(r, maxGross)
	if g1.Sign() == 0 {
		g1.SetInt64(1)
	}
	if g2.Sign() == 0 || g2.Cmp(g1) == 0 {
		g2.Add(g1, big.NewInt(1))
		if g2.Cmp(maxGross) > 0 {
			g2.Sub(g1, big.NewInt(1))
		}
	}
	zeroPool := index%10 == 0
	if zeroPool {
		s.liquidity = new(big.Int)
		g1, g2 = new(big.Int).SetInt64(1), new(big.Int).SetInt64(2)
	} else {
		s.liquidity = new(big.Int).Set(maxGross)
	}
	if index%20 == 1 {
		s.liquidity.Set(maxGross)
	}
	// Build a genuinely random bitmap.  The first half of the bank forces at
	// least three ticks into one word, while the remaining samples spread bits
	// across neighbouring words and include both edge bit positions.
	tickCount := 1 + r.Intn(12)
	if index >= 1000 {
		switch (index - 1000) % 4 {
		case 0:
			tickCount = 64
		case 1:
			tickCount = 65
		case 2:
			tickCount = 128
		default:
			tickCount = 129
		}
	}
	if index < 100 && tickCount < 3 {
		tickCount = 3
	}
	if bsc && tickCount < 4 {
		tickCount = 4
	}
	wordSet := map[int32]bool{}
	bitSet := map[string]bool{}
	for len(s.ticks) < tickCount {
		wordPos := center + int32(r.Intn(3)-1)
		if index < 100 {
			wordPos = center
		}
		bit := r.Intn(256)
		if len(s.ticks) == 0 && index%2 == 0 {
			bit = 0
		}
		if len(s.ticks) == 1 && index%2 == 0 {
			bit = 255
		}
		key := fmt.Sprintf("%d/%d", wordPos, bit)
		if bitSet[key] {
			continue
		}
		bitSet[key] = true
		wordSet[wordPos] = true
		tickValue := (wordPos*256 + int32(bit)) * s.spacing
		gross := pancakeRandomSmall(r, maxGross)
		if gross.Sign() == 0 {
			gross.SetInt64(1)
		}
		netMag := new(big.Int).SetUint64(uint64(1 + r.Intn(1000000)))
		if tickValue > s.tick {
			netMag.Neg(netMag)
		}
		lmGross := pancakeRandomSmall(r, maxGross)
		if lmGross.Sign() == 0 {
			lmGross.SetInt64(1)
		}
		lmNet := new(big.Int).SetUint64(uint64(1 + r.Intn(1000000)))
		if tickValue > s.tick {
			lmNet.Neg(lmNet)
		}
		tickCum := pancakeRandomRandBits(r, 55)
		if r.Intn(2) == 1 {
			tickCum.Neg(tickCum)
		}
		if index == 0 && len(s.ticks) == 0 {
			tickCum = new(big.Int).Neg(new(big.Int).Lsh(big.NewInt(1), 55))
		}
		secondsOutside := pancakeRandomRandBits(r, 32)
		s.ticks = append(s.ticks, pancakeRandomTick{tick: tickValue, gross: gross, net: netMag, fee0: pancakeRandomRandBits(r, 256), fee1: pancakeRandomRandBits(r, 256), tickCumulative: tickCum, secondsPerLiq: pancakeRandomRandBits(r, 160), secondsOutside: secondsOutside, initialized: true, lmGross: lmGross, lmNet: lmNet, lmReward: pancakeRandomRandBits(r, 256)})
	}
	for wordPos := range wordSet {
		s.tickWords[wordPos] = new(big.Int)
	}
	for wordPos := center - 1; wordPos <= center+1; wordPos++ {
		if _, ok := s.tickWords[wordPos]; !ok {
			s.tickWords[wordPos] = new(big.Int)
		}
	}
	for _, tick := range s.ticks {
		wordPos := floorDiv(tick.tick/s.spacing, 256)
		bit := int(tick.tick/s.spacing - wordPos*256)
		s.tickWords[wordPos].SetBit(s.tickWords[wordPos], bit, 1)
	}
	lmMode := index % 3
	s.lmLiquidity = new(big.Int)
	if lmMode == 1 {
		s.lmLiquidity.Div(new(big.Int).Set(maxGross), big.NewInt(2))
	} else if lmMode == 2 {
		s.lmLiquidity.Set(s.liquidity)
	}
	if index%10 == 0 {
		s.lmLiquidity.SetInt64(0)
	}
	if zeroPool {
		s.liquidity.SetInt64(0)
		for i := range s.ticks {
			s.ticks[i].net.SetInt64(0)
			s.ticks[i].lmNet.SetInt64(0)
		}
	}
	if s.lmLiquidity.Sign() == 0 {
		for i := range s.ticks {
			s.ticks[i].lmNet.SetInt64(0)
		}
	}
	sort.Slice(s.ticks, func(i, j int) bool { return s.ticks[i].tick < s.ticks[j].tick })
	observationCount := 1 + r.Intn(int(pc.MaxObservations))
	if index >= 1000 {
		switch (index - 1000) % 4 {
		case 0:
			observationCount = 64
		case 1:
			observationCount = 65
		case 2:
			observationCount = 128
		default:
			observationCount = 129
		}
	}
	s.observations = make([]pancakeRandomObservation, observationCount)
	s.obsNext = uint32(len(s.observations))
	s.obsCardinality = 1 + uint32(r.Intn(int(s.obsNext)))
	s.obsIndex = uint32(r.Intn(int(s.obsCardinality)))
	s.unlocked = true
	for i := range s.observations {
		ts := pancakeRandomRandBits(r, 32)
		tc := pancakeRandomRandBits(r, 55)
		if (i+index)%2 == 1 {
			tc.Neg(tc)
		}
		if index == 0 && i == 0 {
			tc = new(big.Int).Neg(new(big.Int).Lsh(big.NewInt(1), 55))
		}
		s.observations[i] = pancakeRandomObservation{blockTimestamp: ts, tickCumulative: tc, secondsPerLiq: pancakeRandomRandBits(r, 160), initialized: true}
	}
	s.rawBalance0, s.rawBalance1 = pancakeRandomRandBits(r, 256), pancakeRandomRandBits(r, 256)
	if s.rawBalance0.Sign() == 0 {
		s.rawBalance0.SetInt64(100)
	}
	if s.rawBalance1.Sign() == 0 {
		s.rawBalance1.SetInt64(101)
	}
	s.feeGrowth0, s.feeGrowth1 = pancakeRandomRandBits(r, 256), pancakeRandomRandBits(r, 256)
	s.protocolFees0, s.protocolFees1 = pancakeRandomRandBits(r, 128), pancakeRandomRandBits(r, 128)
	s.protocolFees0.Mod(s.protocolFees0, s.rawBalance0)
	s.protocolFees1.Mod(s.protocolFees1, s.rawBalance1)
	s.maxLiquidityPerTick = maxGross
	s.rewardGrowthGlobal = pancakeRandomRandBits(r, 256)
	s.poolPid = new(big.Int).SetUint64(1 + uint64(r.Int63n(1<<31)))
	s.poolAlloc = new(big.Int).SetUint64(1 + uint64(r.Int63n(1<<32)))
	s.totalAlloc = new(big.Int).Add(s.poolAlloc, new(big.Int).SetUint64(uint64(r.Int63n(1<<32))))
	if s.totalAlloc.Sign() == 0 {
		s.totalAlloc.SetInt64(1)
	}
	s.latestCakePerSecond = new(big.Int).SetUint64(1 + uint64(r.Int63n(1<<48)))
	now := uint64(1700000000 + index)
	s.latestEnd = new(big.Int).SetUint64(now + uint64(1+r.Intn(100000)))
	s.viewRewardPerSecond = new(big.Int).Mul(s.latestCakePerSecond, s.poolAlloc)
	s.viewRewardPerSecond.Quo(s.viewRewardPerSecond, s.totalAlloc)
	s.viewEnd = new(big.Int).Set(s.latestEnd)
	s.poolInfoLastReward, s.poolInfoLastUpdate = pancakeRandomRandBits(r, 32), pancakeRandomRandBits(r, 32)
	s.masterChefPoolFee = uint32(base.FeeNumerator)
	s.block = domain.BlockRef{ChainKey: "evm:31337", Number: uint64(100000 + index), Hash: fmt.Sprintf("0x%064x", index+1), ParentHash: fmt.Sprintf("0x%064x", index), TimestampMS: uint64(1700000000+index) * 1000}
	s.anchor = map[string]any{"blockHash": s.block.Hash, "requireCanonical": true}
	if index%3 == 2 {
		s.latestEnd.SetUint64(now - uint64(1+r.Intn(100000)))
		s.viewEnd.Set(s.latestEnd)
	}
	s.lastRewardTimestamp = uint32(now - uint64(r.Intn(100000)))
	if index%3 == 0 {
		s.lastRewardTimestamp = uint32(now + uint64(1+r.Intn(100000)))
	}
	feeLow, feeHigh := uint32(r.Intn(10001)), uint32(r.Intn(10001))
	switch index % 30 {
	case 0:
		feeLow = 0
	case 1:
		feeHigh = 0
	case 15:
		feeLow = 10000
	case 16:
		feeHigh = 10000
	}
	s.feeProtocol = feeLow | feeHigh<<16
	edge := index % 30
	if edge == 2 {
		s.feeGrowth0.SetInt64(0)
	}
	if edge == 17 {
		s.feeGrowth0.Set(pancakeRandomMax(256))
	}
	if edge == 3 {
		s.feeGrowth1.SetInt64(0)
	}
	if edge == 18 {
		s.feeGrowth1.Set(pancakeRandomMax(256))
	}
	if edge == 4 {
		s.protocolFees0.SetInt64(0)
	}
	if edge == 19 {
		s.protocolFees0.Set(pancakeRandomMax(128))
		s.rawBalance0.Set(pancakeRandomMax(256))
	}
	if edge == 5 {
		s.protocolFees1.SetInt64(0)
	}
	if edge == 20 {
		s.protocolFees1.Set(pancakeRandomMax(128))
		s.rawBalance1.Set(pancakeRandomMax(256))
	}
	if edge == 6 {
		s.ticks[0].fee0.SetInt64(0)
	}
	if edge == 21 {
		s.ticks[0].fee0.Set(pancakeRandomMax(256))
	}
	if edge == 7 {
		s.ticks[0].fee1.SetInt64(0)
	}
	if edge == 22 {
		s.ticks[0].fee1.Set(pancakeRandomMax(256))
	}
	if edge == 8 {
		s.ticks[0].tickCumulative.SetInt64(0)
	}
	if edge == 23 {
		s.ticks[0].tickCumulative.Set(pancakeRandomMax(55))
	}
	if edge == 9 {
		s.ticks[0].secondsPerLiq.SetInt64(0)
	}
	if edge == 24 {
		s.ticks[0].secondsPerLiq.Set(pancakeRandomMax(160))
	}
	if edge == 10 {
		s.ticks[0].secondsOutside.SetInt64(0)
	}
	if edge == 25 {
		s.ticks[0].secondsOutside.Set(pancakeRandomMax(32))
	}
	if edge == 11 {
		s.rewardGrowthGlobal.SetInt64(0)
	}
	if edge == 26 {
		s.rewardGrowthGlobal.Set(pancakeRandomMax(256))
	}
	if edge == 12 {
		s.ticks[0].lmReward.SetInt64(0)
	}
	if edge == 27 {
		s.ticks[0].lmReward.Set(pancakeRandomMax(256))
	}
	if edge == 13 {
		s.observations[0].blockTimestamp.SetInt64(0)
	}
	if edge == 28 {
		s.observations[0].blockTimestamp.Set(pancakeRandomMax(32))
	}
	if edge == 14 {
		s.obsIndex = 0
	}
	if edge == 29 {
		s.obsIndex = s.obsCardinality - 1
	}
	if bsc {
		s.initialization = index%2 == 0
		s.flags = make([]bool, len(s.ticks))
		for i := range s.flags {
			s.flags[i] = (index+i)%2 == 0
		}
		for generation := range s.predecessors {
			s.predTicks[generation] = make([]pancakeRandomTick, len(s.ticks))
			for i, tick := range s.ticks {
				gross := pancakeRandomSmall(r, maxGross)
				if gross.Sign() == 0 {
					gross.SetInt64(1)
				}
				net := new(big.Int).SetUint64(uint64(1 + r.Intn(1000000)))
				if r.Intn(2) == 1 {
					net.Neg(net)
				}
				reward := pancakeRandomRandBits(r, 256)
				s.predTicks[generation][i] = pancakeRandomTick{tick: tick.tick, lmGross: gross, lmNet: net, lmReward: reward}
			}
			s.predFlags[generation] = make([]bool, len(s.ticks))
			for i := range s.predFlags[generation] {
				// Encode four independent flag streams.  The first element of
				// each stream is forced to differ so a wrong source cannot pass.
				s.predFlags[generation][i] = r.Intn(2) == 1
				if i < 2 {
					s.predFlags[generation][i] = ((generation+1)>>i)&1 == 1
				}
			}
		}
		if s.lmLiquidity.Sign() == 0 {
			for generation := range s.predTicks {
				for i := range s.predTicks[generation] {
					s.predTicks[generation][i].lmNet.SetInt64(0)
				}
			}
		}
		if len(s.ticks) > 0 {
			s.flags[0] = !s.predFlags[0][0]
			if len(s.flags) >= 2 {
				s.flags[1] = false
			}
			if len(s.flags) >= 3 {
				s.flags[2] = false
			}
		}
	}
	return s
}

type pancakeRandomRPC struct {
	state             *pancakeRandomState
	mu                sync.Mutex
	fail              string
	calls             map[string]int
	encoded           map[string]string
	multicall         bool
	multicallCalls    int
	multicallTargets  []string
	multicallPayloads []string
}

func (f *pancakeRandomRPC) failf(format string, args ...any) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.fail == "" {
		f.fail = fmt.Sprintf(format, args...)
	}
}

func (f *pancakeRandomRPC) RoundTrip(req *http.Request) (*http.Response, error) {
	body, err := io.ReadAll(req.Body)
	if err != nil {
		return nil, err
	}
	var raw json.RawMessage
	if err = json.Unmarshal(body, &raw); err != nil {
		return nil, err
	}
	if len(raw) > 0 && raw[0] == '[' {
		var batch []struct {
			ID     int               `json:"id"`
			Method string            `json:"method"`
			Params []json.RawMessage `json:"params"`
		}
		if json.Unmarshal(raw, &batch) != nil {
			return nil, errors.New("bad batch")
		}
		out := make([]map[string]any, 0, len(batch))
		for _, call := range batch {
			result, callErr := f.one(call.Method, call.Params)
			item := map[string]any{"jsonrpc": "2.0", "id": call.ID}
			if callErr != "" {
				item["error"] = map[string]any{"code": -32000, "message": callErr}
			} else {
				item["result"] = result
			}
			out = append(out, item)
		}
		return pancakeRandomHTTPResponse(out), nil
	}
	var call struct {
		ID     int               `json:"id"`
		Method string            `json:"method"`
		Params []json.RawMessage `json:"params"`
	}
	if json.Unmarshal(raw, &call) != nil {
		return nil, errors.New("bad request")
	}
	result, callErr := f.one(call.Method, call.Params)
	item := map[string]any{"jsonrpc": "2.0", "id": call.ID}
	if callErr != "" {
		item["error"] = map[string]any{"code": -32000, "message": callErr}
	} else {
		item["result"] = result
	}
	return pancakeRandomHTTPResponse(item), nil
}

func pancakeRandomHTTPResponse(value any) *http.Response {
	b, _ := json.Marshal(value)
	return &http.Response{StatusCode: http.StatusOK, Header: make(http.Header), Body: io.NopCloser(bytes.NewReader(b))}
}

func pancakeRandomMulticallResponse(f *pancakeRandomRPC, data string) string {
	raw, _ := hex.DecodeString(strings.TrimPrefix(data, "0x"))
	if len(raw) >= 4 {
		raw = raw[4:]
	}
	if len(raw) < 96 {
		return "0x"
	}
	count := int(new(big.Int).SetBytes(raw[32:64]).Int64())
	values := make([][]byte, 0, count)
	for i := 0; i < count; i++ {
		if 64+i*32+32 > len(raw) {
			return "0x"
		}
		off := int(new(big.Int).SetBytes(raw[64+i*32 : 96+i*32]).Int64())
		base := 64 + off
		if base+96 > len(raw) {
			return "0x"
		}
		address := "0x" + hex.EncodeToString(raw[base+12:base+32])
		length := int(new(big.Int).SetBytes(raw[base+64 : base+96]).Int64())
		start := base + 96
		if start+length > len(raw) {
			return "0x"
		}
		payload := "0x" + hex.EncodeToString(raw[start:start+length])
		f.multicallCalls++
		f.multicallTargets = append(f.multicallTargets, strings.ToLower(address))
		f.multicallPayloads = append(f.multicallPayloads, strings.ToLower(payload))
		key := strings.ToLower(address) + ":" + strings.ToLower(payload)
		result, ok := f.encoded[key]
		if !ok {
			f.failf("multicall unknown %s count=%d raw=%d", key, count, len(raw))
			return "0x"
		}
		item, _ := hex.DecodeString(strings.TrimPrefix(result, "0x"))
		values = append(values, item)
	}
	if f.state.bad == "multi-subcall" && len(values) > 0 {
		values[0] = []byte{1}
	}
	height := f.state.block.Number
	if f.state.bad == "multi-height" {
		height++
	}
	return pancakeRandomEncodePinnedMulticall(height, values, f.state.bad == "multi-length")
}

func pancakeRandomEncodePinnedMulticall(height uint64, values [][]byte, badLength bool) string {
	count := len(values)
	words := []string{pancakeRandomWord(new(big.Int).SetUint64(height)), pancakeRandomWord(big.NewInt(64)), pancakeRandomWord(new(big.Int).SetUint64(uint64(count)))}
	offset := count
	for _, value := range values {
		words = append(words, pancakeRandomWord(new(big.Int).SetUint64(uint64(32*offset))))
		offset += 1 + len(value)/32
	}
	offset = count
	for _, value := range values {
		length := len(value)
		if badLength {
			length++
		}
		words = append(words, pancakeRandomWord(new(big.Int).SetUint64(uint64(length))))
		for start := 0; start < len(value); start += 32 {
			chunk := make([]byte, 32)
			copy(chunk, value[start:min(start+32, len(value))])
			words = append(words, hex.EncodeToString(chunk))
		}
		offset += 1 + len(value)/32
	}
	return "0x" + strings.Join(words, "")
}

func (f *pancakeRandomRPC) one(method string, params []json.RawMessage) (string, string) {
	s := f.state
	if len(params) != 2 {
		f.failf("%s missing fixed anchor", method)
		return "", "bad params"
	}
	var anchor map[string]any
	if json.Unmarshal(params[1], &anchor) != nil || anchor["blockHash"] != s.block.Hash || anchor["requireCanonical"] != true {
		f.failf("unbound call %s", method)
		return "", "wrong anchor"
	}
	if method == "eth_getCode" {
		var address string
		_ = json.Unmarshal(params[0], &address)
		address = strings.ToLower(address)
		multicallAddress, _ := v3MulticallDeployment(s.block.ChainKey)
		if s.bad == "multi-hash" && address == strings.ToLower(multicallAddress) {
			return "0x6001", ""
		}
		if s.bad == "pool-code" && address == strings.ToLower(s.pool) {
			return "0x6001", ""
		}
		if s.bad == "lm-code" && address == strings.ToLower(s.lm) {
			return "0x6001", ""
		}
		if s.bad == "chef-code" && address == strings.ToLower(s.chef) {
			return "0x6001", ""
		}
		if s.bad == "factory-code" && address == strings.ToLower(s.factory) {
			return "0x6001", ""
		}
		if (s.bad == "token0-code" && address == strings.ToLower(s.token0)) || (s.bad == "token1-code" && address == strings.ToLower(s.token1)) {
			return "0x6001", ""
		}
		for i, pred := range s.predecessors {
			if s.bad == fmt.Sprintf("pred%d-code", i) && address == strings.ToLower(pred) {
				return "0x6001", ""
			}
		}
		if code, ok := s.codes[address]; ok {
			return code, ""
		}
		f.failf("unknown code target %s", address)
		return "", "unknown code"
	}
	if method != "eth_call" {
		f.failf("unexpected method %s", method)
		return "", "unexpected method"
	}
	var call map[string]string
	if json.Unmarshal(params[0], &call) != nil {
		return "", "bad call"
	}
	to, data := strings.ToLower(call["to"]), strings.ToLower(call["data"])
	if f.encoded == nil {
		f.encoded = pancakeRandomEncode(s)
	}
	multicallAddress, _ := v3MulticallDeployment(s.block.ChainKey)
	if f.multicall && to == strings.ToLower(multicallAddress) {
		return pancakeRandomMulticallResponse(f, data), ""
	}
	key := to + ":" + data
	if f.calls == nil {
		f.calls = map[string]int{}
	}
	f.calls[key]++
	if f.encoded == nil {
		f.encoded = pancakeRandomEncode(s)
	}
	result, ok := f.encoded[key]
	if !ok {
		f.failf("unknown getter %s", key)
		return "", "unknown getter"
	}
	if override, ok := s.mutations[key]; ok {
		result = override
	}
	selector := data[:10]
	switch {
	case s.bad == "fee" && to == strings.ToLower(s.pool) && selector == pancakeRandomSelector("fee()"):
		raw := strings.TrimPrefix(result, "0x")
		n, _ := new(big.Int).SetString(raw, 16)
		n.Add(n, big.NewInt(1))
		result = "0x" + pancakeRandomWord(n)
	case s.bad == "spacing" && to == strings.ToLower(s.pool) && selector == pancakeRandomSelector("tickSpacing()"):
		result = "0x" + pancakeRandomWord(new(big.Int))
	case s.bad == "slot-size" && to == strings.ToLower(s.pool) && selector == pancakeRandomSelector("slot0()"):
		result = "0x01"
	case s.bad == "slot-lock" && to == strings.ToLower(s.pool) && selector == pancakeRandomSelector("slot0()"):
		if f.calls[key] == 1 {
			raw, _ := hex.DecodeString(strings.TrimPrefix(result, "0x"))
			for i := 0; i < 32; i++ {
				raw[6*32+i] = 0
			}
			result = "0x" + hex.EncodeToString(raw)
		}
	case s.bad == "repeated-slot" && to == strings.ToLower(s.pool) && selector == pancakeRandomSelector("slot0()"):
		if f.calls[key] > 1 {
			raw, _ := hex.DecodeString(strings.TrimPrefix(result, "0x"))
			raw[31] ^= 1
			result = "0x" + hex.EncodeToString(raw)
		}
	case s.bad == "protocol-range" && to == strings.ToLower(s.pool) && selector == pancakeRandomSelector("slot0()") && f.calls[key] == 1:
		raw, _ := hex.DecodeString(strings.TrimPrefix(result, "0x"))
		copy(raw[5*32:6*32], pancakeRandomWordBytes(new(big.Int).SetUint64(10001)))
		result = "0x" + hex.EncodeToString(raw)
	case s.bad == "slot-tick-range" && to == strings.ToLower(s.pool) && selector == pancakeRandomSelector("slot0()"):
		raw, _ := hex.DecodeString(strings.TrimPrefix(result, "0x"))
		copy(raw[32:64], func() []byte { b := make([]byte, 32); b[0] = 1 << 0; b[31] = 0; return b }())
		result = "0x" + hex.EncodeToString(raw)
	case s.bad == "liquidity-width" && to == strings.ToLower(s.pool) && selector == pancakeRandomSelector("liquidity()"):
		result = "0x" + pancakeRandomWord(new(big.Int).Lsh(big.NewInt(1), 128))
	case s.bad == "bitmap-size" && to == strings.ToLower(s.pool) && selector == pancakeRandomSelector("tickBitmap(int16)"):
		result = "0x01"
	case s.bad == "lm-pointer" && to == strings.ToLower(s.pool) && selector == pancakeRandomSelector("lmPool()"):
		result = "0x" + pancakeRandomWord(new(big.Int))
	case (s.bad == "parent-binding" || s.bad == "bsc-parent-binding") && to == strings.ToLower(s.lm) && selector == pancakeRandomSelector("pool()"):
		result = "0x" + pancakeRandomWord(new(big.Int))
	case s.bad == "factory-unregistered" && to == strings.ToLower(s.factory) && selector == pancakeRandomSelector("getPool(address,address,uint24)"):
		result = "0x" + pancakeRandomWord(new(big.Int))
	case s.bad == "pool-deployer" && to == strings.ToLower(s.factory) && selector == pancakeRandomSelector("poolDeployer()"):
		result = "0x" + pancakeRandomWord(new(big.Int))
	case s.bad == "chef-pointer" && to == strings.ToLower(s.lm) && selector == pancakeRandomSelector("masterChef()"):
		result = "0x" + pancakeRandomWord(new(big.Int))
	case s.bad == "chef-immutable" && to == strings.ToLower(s.chef) && selector == pancakeRandomSelector("CAKE()"):
		result = "0x" + pancakeRandomAddrWord(s.weth)
	case s.bad == "reward-view" && to == strings.ToLower(s.chef) && selector == pancakeRandomSelector("getLatestPeriodInfo(address)"):
		raw, _ := hex.DecodeString(strings.TrimPrefix(result, "0x"))
		raw[31] ^= 1
		result = "0x" + hex.EncodeToString(raw)
	case s.bad == "oracle-high" && selector == pancakeRandomSelector("observations(uint256)"):
		raw, _ := hex.DecodeString(strings.TrimPrefix(result, "0x"))
		raw[64] |= 1
		result = "0x" + hex.EncodeToString(raw)
	case s.bad == "core-tick-zero" && to == strings.ToLower(s.pool) && selector == pancakeRandomSelector("ticks(int24)"):
		raw, _ := hex.DecodeString(strings.TrimPrefix(result, "0x"))
		for i := 0; i < 32; i++ {
			raw[i] = 0
		}
		result = "0x" + hex.EncodeToString(raw)
	case s.bad == "lm-tick-zero" && to == strings.ToLower(s.lm) && selector == pancakeRandomSelector("lmTicks(int24)"):
		raw, _ := hex.DecodeString(strings.TrimPrefix(result, "0x"))
		for i := 0; i < 32; i++ {
			raw[i] = 0
		}
		result = "0x" + hex.EncodeToString(raw)
	case s.bad == "lm-tick-width" && to == strings.ToLower(s.lm) && selector == pancakeRandomSelector("lmTicks(int24)"):
		raw, _ := hex.DecodeString(strings.TrimPrefix(result, "0x"))
		copy(raw[32:64], pancakeRandomWordBytes(new(big.Int).Lsh(big.NewInt(1), 127)))
		result = "0x" + hex.EncodeToString(raw)
	case s.bad == "obs-limit" && to == strings.ToLower(s.pool) && selector == pancakeRandomSelector("slot0()"):
		if f.calls[key] > 1 {
			raw, _ := hex.DecodeString(strings.TrimPrefix(result, "0x"))
			copy(raw[4*32:5*32], pancakeRandomWordBytes(new(big.Int).SetUint64(uint64(pancakeRandomConfig(s.cfg).MaxObservations+1))))
			result = "0x" + hex.EncodeToString(raw)
		}
	case s.bad == "raw-balance" && to == strings.ToLower(s.token0) && selector == pancakeRandomSelector("balanceOf(address)"):
		result = "0x" + pancakeRandomWord(new(big.Int))
	case s.bad == "max-liquidity" && to == strings.ToLower(s.pool) && selector == pancakeRandomSelector("maxLiquidityPerTick()"):
		n, _ := new(big.Int).SetString(strings.TrimPrefix(result, "0x"), 16)
		n.Add(n, big.NewInt(1))
		result = "0x" + pancakeRandomWord(n)
	case s.bad == "obs-unused" && to == strings.ToLower(s.pool) && selector == pancakeRandomSelector("observations(uint256)"):
		raw, _ := hex.DecodeString(strings.TrimPrefix(result, "0x"))
		for i := 0; i < 32; i++ {
			raw[3*32+i] = 0
		}
		result = "0x" + hex.EncodeToString(raw)
	case s.bad == "bsc-pred-binding" && to == strings.ToLower(s.lm) && selector == pancakeRandomSelector("firstLMPool()"):
		result = "0x" + pancakeRandomWord(new(big.Int))
	case s.bad == "bsc-lineage" && s.bsc && to == strings.ToLower(s.predecessors[1]) && selector == pancakeRandomSelector("OldLMPool()"):
		result = "0x" + pancakeRandomWord(new(big.Int))
	case s.bad == "bsc-parent" && s.bsc && to == strings.ToLower(s.predecessors[0]) && selector == pancakeRandomSelector("pool()"):
		result = "0x" + pancakeRandomWord(new(big.Int))
	case s.bsc && s.bad == "bsc-parent1" && to == strings.ToLower(s.predecessors[1]) && selector == pancakeRandomSelector("pool()"):
		result = "0x" + pancakeRandomWord(new(big.Int))
	case s.bsc && s.bad == "bsc-parent2" && to == strings.ToLower(s.predecessors[2]) && selector == pancakeRandomSelector("masterChef()"):
		result = "0x" + pancakeRandomWord(new(big.Int))
	case s.bsc && s.bad == "bsc-lineage2" && to == strings.ToLower(s.predecessors[2]) && selector == pancakeRandomSelector("firstLMPool()"):
		result = "0x" + pancakeRandomWord(new(big.Int))
	case s.bad == "bsc-pred-tick-zero" && s.bsc && to == strings.ToLower(s.predecessors[0]) && selector == pancakeRandomSelector("lmTicks(int24)"):
		raw, _ := hex.DecodeString(strings.TrimPrefix(result, "0x"))
		for i := 0; i < 32; i++ {
			raw[i] = 0
		}
		result = "0x" + hex.EncodeToString(raw)
	case s.bad == "flag-invalid" && s.bsc && selector == pancakeRandomSelector("lmTicksFlag(int24)"):
		result = "0x" + pancakeRandomWord(new(big.Int).SetUint64(2))
	}
	return result, ""
}

func pancakeRandomRead(s *pancakeRandomState) (domain.Pool, error, *pancakeRandomRPC) {
	client := rpc.New([]string{"http://pancake-random.invalid"}, time.Second, 1<<20)
	transport := &pancakeRandomRPC{state: s, calls: map[string]int{}, multicall: (s.cfg.PancakeLm != nil && s.cfg.PancakeLm.TickReadMulticall) || (s.cfg.PancakeBscLm != nil && s.cfg.PancakeBscLm.Ledger.TickReadMulticall)}
	client.HTTP.Transport = transport
	a := Adapter{Client: client, Chain: config.Chain{Key: s.block.ChainKey}}
	ctx := context.Background()
	if (s.cfg.PancakeLm != nil && s.cfg.PancakeLm.TickReadMulticall) || (s.cfg.PancakeBscLm != nil && s.cfg.PancakeBscLm.Ledger.TickReadMulticall) {
		address, digest := v3MulticallDeployment(s.block.ChainKey)
		session := &nativeReadSession{ctx: ctx, remaining: 1 << 30}
		a.nativeCode = &nativeBlockCode{hash: s.block.Hash, session: session}
		_ = a.nativeCode.remember(address, digest, []byte{0x60, 0x00})
	}
	var pool domain.Pool
	var err error
	if s.bsc {
		pool, err = a.readPancakeBscLm(ctx, s.cfg, s.anchor, s.block)
	} else {
		pool, err = a.readPancakeLm(ctx, s.cfg, s.anchor, s.block)
	}
	return pool, err, transport
}

func pancakeRandomFixtureReads(reads []struct {
	To     string `json:"to"`
	Data   string `json:"data"`
	Result string `json:"result"`
}) []struct{ To, Data, Result string } {
	out := make([]struct{ To, Data, Result string }, len(reads))
	for i, read := range reads {
		out[i] = struct{ To, Data, Result string }{read.To, read.Data, read.Result}
	}
	return out
}

func pancakeRandomFixtureMap(reads []struct {
	To     string `json:"to"`
	Data   string `json:"data"`
	Result string `json:"result"`
}) map[string]string {
	out := map[string]string{}
	for _, read := range reads {
		out[strings.ToLower(read.To)+":"+strings.ToLower(read.Data)] = read.Result
	}
	return out
}

func TestRandomStatePancakeFixtureEncoding(t *testing.T) {
	t.Parallel()
	regular := pancakeRandomCachedOriginal(t)
	c := regular.Cases[2]
	reads := pancakeRandomFixtureReads(c.Original.SourceBefore.Reads)
	s := pancakeRandomStateFromPool(c.Pool, c.Config, pancakeRandomCloneCodes(regular.Deployment), false, reads)
	got := pancakeRandomEncode(s)
	want := pancakeRandomFixtureMap(c.Original.SourceBefore.Reads)
	if len(got) != len(want) {
		for key := range want {
			if _, ok := got[key]; !ok {
				t.Logf("missing regular %s", key)
			}
		}
		for key := range got {
			if _, ok := want[key]; !ok {
				t.Logf("extra regular %s", key)
			}
		}
		t.Fatalf("regular fixture getter count got=%d want=%d", len(got), len(want))
	}
	for key, value := range want {
		if got[key] != value {
			t.Fatalf("regular fixture encoding mismatch %s got=%s want=%s", key, got[key], value)
		}
	}
	bsc := pancakeRandomCachedBSCOriginal(t)
	bc := bsc.Cases[2]
	breads := pancakeRandomFixtureReads(bc.Original.SourceBefore.Reads)
	bs := pancakeRandomStateFromPool(bc.Pool, bc.Config, pancakeRandomCloneCodes(bsc.Deployment), true, breads)
	got = pancakeRandomEncode(bs)
	want = pancakeRandomFixtureMap(bc.Original.SourceBefore.Reads)
	if len(got) != len(want) {
		for key := range want {
			if _, ok := got[key]; !ok {
				t.Logf("missing BSC %s", key)
			}
		}
		for key := range got {
			if _, ok := want[key]; !ok {
				t.Logf("extra BSC %s", key)
			}
		}
		t.Fatalf("BSC fixture getter count got=%d want=%d", len(got), len(want))
	}
	for key, value := range want {
		if got[key] != value {
			t.Fatalf("BSC fixture encoding mismatch %s got=%s want=%s", key, got[key], value)
		}
	}
}

func TestRandomStatePancake(t *testing.T) {
	t.Parallel()
	regular := pancakeRandomCachedOriginal(t)
	rc := regular.Cases[2]
	rng := rand.New(rand.NewSource(0x70616e63616b65))
	var ticksNegative, ticksPositive, zeroLiquidity, lmZero, lmPartial, lmEqual, bitmapWide, rewardNotStarted, rewardActive, rewardEnded int
	edgeZero, edgeMax := map[string]int{}, map[string]int{}
	for i := 0; i < 220; i++ {
		s := pancakeRandomGenerate(rng, rc.Config, pancakeRandomCloneCodes(regular.Deployment), false, i)
		got, err, tr := pancakeRandomRead(s)
		if err != nil {
			t.Fatalf("regular sample %d: %v", i, err)
		}
		if tr.fail != "" {
			t.Fatal(tr.fail)
		}
		want := pancakeRandomExpected(s)
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("regular sample %d mismatch\ngot=%#v\nwant=%#v", i, got, want)
		}
		if s.ticks[0].tick < 0 {
			ticksNegative++
		}
		for _, tick := range s.ticks {
			if tick.tick > 0 {
				ticksPositive++
				break
			}
		}
		if s.liquidity.Sign() == 0 {
			zeroLiquidity++
		}
		if s.lmLiquidity.Sign() == 0 {
			lmZero++
		} else if s.lmLiquidity.Cmp(s.liquidity) == 0 {
			lmEqual++
		} else {
			lmPartial++
		}
		words := map[int32]bool{}
		for _, tick := range s.ticks {
			words[floorDiv(tick.tick/s.spacing, 256)] = true
		}
		if len(words) >= 2 {
			bitmapWide++
		}
		if s.lastRewardTimestamp > uint32(s.block.TimestampMS/1000) {
			rewardNotStarted++
		} else if s.latestEnd.Cmp(new(big.Int).SetUint64(s.block.TimestampMS/1000)) > 0 {
			rewardActive++
		} else {
			rewardEnded++
		}
		recordEdge := func(name string, value, maximum *big.Int) {
			if value.Sign() == 0 {
				edgeZero[name]++
			}
			if value.Cmp(maximum) == 0 {
				edgeMax[name]++
			}
		}
		recordEdge("fee_low", new(big.Int).SetUint64(uint64(s.feeProtocol&0xffff)), new(big.Int).SetUint64(10000))
		recordEdge("fee_high", new(big.Int).SetUint64(uint64(s.feeProtocol>>16)), new(big.Int).SetUint64(10000))
		recordEdge("fee_growth0", s.feeGrowth0, pancakeRandomMax(256))
		recordEdge("fee_growth1", s.feeGrowth1, pancakeRandomMax(256))
		recordEdge("protocol_fee0", s.protocolFees0, pancakeRandomMax(128))
		recordEdge("protocol_fee1", s.protocolFees1, pancakeRandomMax(128))
		recordEdge("tick_fee0", s.ticks[0].fee0, pancakeRandomMax(256))
		recordEdge("tick_fee1", s.ticks[0].fee1, pancakeRandomMax(256))
		recordEdge("tick_cumulative", s.ticks[0].tickCumulative, pancakeRandomMax(55))
		recordEdge("seconds_per_liquidity", s.ticks[0].secondsPerLiq, pancakeRandomMax(160))
		recordEdge("seconds_outside", s.ticks[0].secondsOutside, pancakeRandomMax(32))
		recordEdge("reward_growth", s.rewardGrowthGlobal, pancakeRandomMax(256))
		recordEdge("lm_reward", s.ticks[0].lmReward, pancakeRandomMax(256))
		recordEdge("observation_timestamp", s.observations[0].blockTimestamp, pancakeRandomMax(32))
		recordEdge("observation_index", new(big.Int).SetUint64(uint64(s.obsIndex)), new(big.Int).SetUint64(uint64(s.obsCardinality-1)))
	}
	if ticksNegative < 50 || ticksPositive < 50 || zeroLiquidity < 20 || lmZero < 20 || lmPartial < 20 || lmEqual < 20 || bitmapWide < 50 || rewardNotStarted < 30 || rewardActive < 30 || rewardEnded < 30 {
		t.Fatalf("coverage ticks(-,+)=%d,%d zero=%d lm=%d/%d/%d bitmap=%d rewards=%d/%d/%d", ticksNegative, ticksPositive, zeroLiquidity, lmZero, lmPartial, lmEqual, bitmapWide, rewardNotStarted, rewardActive, rewardEnded)
	}
	for _, name := range []string{"fee_low", "fee_high", "fee_growth0", "fee_growth1", "protocol_fee0", "protocol_fee1", "tick_fee0", "tick_fee1", "tick_cumulative", "seconds_per_liquidity", "seconds_outside", "reward_growth", "lm_reward", "observation_timestamp", "observation_index"} {
		if edgeZero[name] < 5 || edgeMax[name] < 5 {
			t.Fatalf("packed field %s zero=%d max=%d", name, edgeZero[name], edgeMax[name])
		}
	}

	bsc := pancakeRandomCachedBSCOriginal(t)
	bc := bsc.Cases[2]
	var bTicksNegative, bTicksPositive, bZeroLiquidity, bLmZero, bLmPartial, bLmEqual, bBitmapWide, bRewardNotStarted, bRewardActive, bRewardEnded int
	for i := 0; i < 220; i++ {
		s := pancakeRandomGenerate(rng, bc.Config, pancakeRandomCloneCodes(bsc.Deployment), true, i)
		got, err, tr := pancakeRandomRead(s)
		if err != nil {
			t.Fatalf("BSC sample %d: %v", i, err)
		}
		if tr.fail != "" {
			t.Fatal(tr.fail)
		}
		want := pancakeRandomExpected(s)
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("BSC sample %d mismatch\ngot=%#v\nwant=%#v", i, got, want)
		}
		if got.PancakeBscLm == nil || len(got.PancakeBscLm.Predecessors) != 3 || got.PancakeBscLm.Ledger.BlockHash != s.block.Hash {
			t.Fatalf("BSC sample %d missing predecessor lineage", i)
		}
		streams := append([][]bool{s.flags}, s.predFlags[:]...)
		for a := range streams {
			for b := a + 1; b < len(streams); b++ {
				if len(streams[a]) == len(streams[b]) {
					equal := true
					for j := range streams[a] {
						if streams[a][j] != streams[b][j] {
							equal = false
							break
						}
					}
					if equal {
						t.Fatalf("BSC sample %d flag streams %d and %d equal", i, a, b)
					}
				}
			}
		}
		if s.ticks[0].tick < 0 {
			bTicksNegative++
		}
		for _, tick := range s.ticks {
			if tick.tick > 0 {
				bTicksPositive++
				break
			}
		}
		if s.liquidity.Sign() == 0 {
			bZeroLiquidity++
		}
		if s.lmLiquidity.Sign() == 0 {
			bLmZero++
		} else if s.lmLiquidity.Cmp(s.liquidity) == 0 {
			bLmEqual++
		} else {
			bLmPartial++
		}
		words := map[int32]bool{}
		for _, tick := range s.ticks {
			words[floorDiv(tick.tick/s.spacing, 256)] = true
		}
		if len(words) >= 2 {
			bBitmapWide++
		}
		now := uint32(s.block.TimestampMS / 1000)
		if s.lastRewardTimestamp > now {
			bRewardNotStarted++
		} else if s.latestEnd.Cmp(new(big.Int).SetUint64(uint64(now))) > 0 {
			bRewardActive++
		} else {
			bRewardEnded++
		}
	}
	if bTicksNegative < 50 || bTicksPositive < 50 || bZeroLiquidity < 20 || bLmZero < 20 || bLmPartial < 20 || bLmEqual < 20 || bBitmapWide < 50 || bRewardNotStarted < 30 || bRewardActive < 30 || bRewardEnded < 30 {
		t.Fatalf("BSC coverage ticks(-,+)=%d,%d zero=%d lm=%d/%d/%d bitmap=%d rewards=%d/%d/%d", bTicksNegative, bTicksPositive, bZeroLiquidity, bLmZero, bLmPartial, bLmEqual, bBitmapWide, bRewardNotStarted, bRewardActive, bRewardEnded)
	}
}

func TestRandomStatePancakeMulticall(t *testing.T) {
	t.Parallel()
	regular := pancakeRandomCachedOriginal(t)
	rc := regular.Cases[2]
	bsc := pancakeRandomCachedBSCOriginal(t)
	bc := bsc.Cases[2]
	rng := rand.New(rand.NewSource(0x6d756c746970616e))
	cases := []struct {
		cfg   config.PoolConfig
		codes map[string]string
		bsc   bool
	}{
		{rc.Config, pancakeRandomCloneCodes(regular.Deployment), false},
		{bc.Config, pancakeRandomCloneCodes(bsc.Deployment), true},
	}
	for _, tc := range cases {
		cfg := tc.cfg
		if tc.bsc {
			ledger := cfg.PancakeBscLm.Ledger
			ledger.TickReadMulticall = true
			ledger.MaxInitializedTicks = 256
			ledger.MaxObservations = 129
			cfg.PancakeBscLm = &config.PancakeBscLmConfig{Ledger: ledger, Predecessors: cfg.PancakeBscLm.Predecessors}
		} else {
			v := *cfg.PancakeLm
			v.TickReadMulticall = true
			v.MaxInitializedTicks = 256
			v.MaxObservations = 129
			cfg.PancakeLm = &v
		}
		for i := 0; i < 60; i++ {
			s := pancakeRandomGenerate(rng, cfg, tc.codes, tc.bsc, 1000+i)
			s.block.ChainKey = "evm:56"
			got, err, transport := pancakeRandomRead(s)
			if err != nil {
				t.Fatalf("multicall sample %d bsc=%v: %v transport=%s", i, tc.bsc, err, transport.fail)
			}
			want := pancakeRandomExpected(s)
			if !reflect.DeepEqual(got, want) {
				t.Fatalf("multicall sample %d bsc=%v mismatch\ngot=%#v\nwant=%#v", i, tc.bsc, got, want)
			}
			if transport.multicallCalls < 1 {
				t.Fatalf("multicall sample %d bsc=%v had no aggregate calls", i, tc.bsc)
			}
			for j, payload := range transport.multicallPayloads {
				targetOK := transport.multicallTargets[j] == strings.ToLower(s.pool) || transport.multicallTargets[j] == strings.ToLower(s.lm)
				for _, pred := range s.predecessors {
					targetOK = targetOK || transport.multicallTargets[j] == strings.ToLower(pred)
				}
				if !targetOK {
					t.Fatalf("multicall sample %d target=%s", i, transport.multicallTargets[j])
				}
				if !strings.HasPrefix(payload, strings.ToLower(pancakeRandomSelector("ticks(int24)"))) && !strings.HasPrefix(payload, strings.ToLower(pancakeRandomSelector("lmTicks(int24)"))) && !strings.HasPrefix(payload, strings.ToLower(pancakeRandomSelector("lmTicksFlag(int24)"))) && !strings.HasPrefix(payload, strings.ToLower(pancakeRandomSelector("observations(uint256)"))) {
					t.Fatalf("multicall sample %d unexpected selector %s", i, payload[:10])
				}
			}
		}
	}
	for _, bad := range []struct{ name, want string }{
		{"multi-subcall", "V3_ABI_SIZE"},
		{"multi-length", "V3_TICK_MULTICALL_LAYOUT"},
		{"multi-height", "V3_TICK_MULTICALL_ANCHOR"},
	} {
		for i := 0; i < 10; i++ {
			cfg := rc.Config
			v := *cfg.PancakeLm
			v.TickReadMulticall = true
			v.MaxInitializedTicks = 256
			v.MaxObservations = 129
			cfg.PancakeLm = &v
			s := pancakeRandomGenerate(rng, cfg, pancakeRandomCloneCodes(regular.Deployment), false, 1000+i)
			s.block.ChainKey = "evm:56"
			s.bad = bad.name
			if bad.name == "multi-height" {
				s.bad = "multi-height"
			}
			got, err, _ := pancakeRandomRead(s)
			if err == nil || err.Error() != bad.want {
				t.Fatalf("multicall bad mode %s sample %d got=%#v err=%v want=%s", bad.name, i, got, err, bad.want)
			}
		}
	}
	for i := 0; i < 10; i++ {
		s := pancakeRandomGenerate(rng, rc.Config, pancakeRandomCloneCodes(regular.Deployment), false, 1000+i)
		s.block.ChainKey = "evm:56"
		s.bad = "multi-hash"
		client := rpc.New([]string{"http://pancake-random-multicall.invalid"}, time.Second, 1<<20)
		transport := &pancakeRandomRPC{state: s, calls: map[string]int{}}
		client.HTTP.Transport = transport
		a := Adapter{Client: client, Chain: config.Chain{Key: "evm:56"}}
		address, digest := v3MulticallDeployment("evm:56")
		if _, err := a.verifyCode(context.Background(), address, digest, s.anchor); err == nil || err.Error() != "STABLE_CODE_HASH_MISMATCH" {
			t.Fatalf("multicall hash sample %d got %v", i, err)
		}
	}
}

func TestRandomStatePancakeInvalid(t *testing.T) {
	t.Parallel()
	regular := pancakeRandomCachedOriginal(t)
	rc := regular.Cases[2]
	regularBad := []struct{ name, want string }{
		{"fixed", "PANCAKE_LM_FIXED_BANK_CONFIG"}, {"pool-code", "V3_CODE_HASH_MISMATCH"}, {"lm-code", "STABLE_CODE_HASH_MISMATCH"}, {"factory-code", "STABLE_CODE_HASH_MISMATCH"}, {"chef-code", "STABLE_CODE_HASH_MISMATCH"}, {"token0-code", "STABLE_CODE_HASH_MISMATCH"}, {"token1-code", "STABLE_CODE_HASH_MISMATCH"}, {"fee", "V3_FEE_MISMATCH"}, {"spacing", "V3_SPACING_MISMATCH"}, {"slot-size", "V3_ABI_SIZE"}, {"liquidity-width", "V3_ABI_UNSIGNED_WIDTH"}, {"slot-lock", "V3_POOL_LOCKED"}, {"repeated-slot", "PANCAKE_LM_REPEATED_SLOT0"}, {"protocol-range", "V3_PROTOCOL_FEE_RANGE"}, {"slot-tick-range", "V3_TICK_RANGE"}, {"bitmap-size", "V3_ABI_SIZE"}, {"lm-pointer", "PANCAKE_LM_POINTER"}, {"parent-binding", "PANCAKE_LM_PARENT_BINDING"}, {"chef-pointer", "PANCAKE_LM_MASTER_CHEF_POINTER"}, {"chef-immutable", "PANCAKE_LM_MASTER_CHEF_IMMUTABLE"}, {"reward-view", "PANCAKE_LM_REWARD_VIEW_MISMATCH"}, {"oracle-high", "V3_ABI_UNSIGNED_WIDTH"}, {"core-tick-zero", "V3_INCOMPLETE_TICKS"}, {"lm-tick-zero", "PANCAKE_LM_TICK_VALUES"}, {"lm-tick-width", "V3_ABI_SIGNED_WIDTH"}, {"obs-limit", "PANCAKE_LM_OBSERVATION_LIMIT"}, {"raw-balance", "PANCAKE_LM_PROTOCOL_RAW_BALANCE"}, {"obs-unused", "PANCAKE_LM_UNUSED_OBSERVATION"}, {"factory-unregistered", "PANCAKE_LM_CODE_OR_LOCK"}, {"pool-deployer", "PANCAKE_LM_RUNTIME_IMMUTABLE"},
	}
	rng := rand.New(rand.NewSource(0x70616e63616b65))
	for _, tc := range regularBad {
		for n := 0; n < 10; n++ {
			s := pancakeRandomGenerate(rng, rc.Config, pancakeRandomCloneCodes(regular.Deployment), false, 500+n)
			s.bad = tc.name
			if tc.name == "fixed" {
				copy := *s.cfg.PancakeLm
				copy.TokenPolicy = "reject"
				s.cfg.PancakeLm = &copy
			}
			if tc.name == "raw-balance" {
				s.protocolFees0.SetInt64(1)
			}
			_, err, _ := pancakeRandomRead(s)
			if err == nil || err.Error() != tc.want {
				t.Fatalf("regular %s case %d got %v want %s", tc.name, n, err, tc.want)
			}
		}
	}

	bsc := pancakeRandomCachedBSCOriginal(t)
	bc := bsc.Cases[2]
	bscBad := []struct{ name, want string }{
		{"config-required", "BSC4_CONFIG_REQUIRED"}, {"pool-code", "V3_CODE_HASH_MISMATCH"}, {"lm-code", "STABLE_CODE_HASH_MISMATCH"}, {"factory-code", "STABLE_CODE_HASH_MISMATCH"}, {"chef-code", "STABLE_CODE_HASH_MISMATCH"}, {"token0-code", "STABLE_CODE_HASH_MISMATCH"}, {"token1-code", "STABLE_CODE_HASH_MISMATCH"}, {"pred0-code", "STABLE_CODE_HASH_MISMATCH"}, {"pred1-code", "STABLE_CODE_HASH_MISMATCH"}, {"pred2-code", "STABLE_CODE_HASH_MISMATCH"}, {"fee", "V3_FEE_MISMATCH"}, {"spacing", "V3_SPACING_MISMATCH"}, {"slot-size", "V3_ABI_SIZE"}, {"liquidity-width", "V3_ABI_UNSIGNED_WIDTH"}, {"slot-lock", "V3_POOL_LOCKED"}, {"repeated-slot", "PANCAKE_LM_REPEATED_SLOT0"}, {"protocol-range", "V3_PROTOCOL_FEE_RANGE"}, {"slot-tick-range", "V3_TICK_RANGE"}, {"bitmap-size", "V3_ABI_SIZE"}, {"lm-pointer", "PANCAKE_LM_POINTER"}, {"bsc-parent-binding", "PANCAKE_LM_IDENTITY"}, {"chef-pointer", "PANCAKE_LM_MASTER_CHEF_POINTER"}, {"chef-immutable", "PANCAKE_LM_MASTER_CHEF_IMMUTABLE"}, {"reward-view", "PANCAKE_LM_REWARD_VIEW_MISMATCH"}, {"oracle-high", "V3_ABI_UNSIGNED_WIDTH"}, {"core-tick-zero", "V3_INCOMPLETE_TICKS"}, {"lm-tick-zero", "PANCAKE_LM_TICK_VALUES"}, {"lm-tick-width", "V3_ABI_SIGNED_WIDTH"}, {"obs-limit", "PANCAKE_LM_OBSERVATION_LIMIT"}, {"raw-balance", "PANCAKE_LM_PROTOCOL_RAW_BALANCE"}, {"obs-unused", "PANCAKE_LM_UNUSED_OBSERVATION"}, {"factory-unregistered", "PANCAKE_LM_CODE_OR_LOCK"}, {"pool-deployer", "PANCAKE_LM_RUNTIME_IMMUTABLE"}, {"flag-invalid", "V3_ABI_UNSIGNED_WIDTH"}, {"bsc-pred-binding", "BSC4_PREDECESSOR_BINDING"}, {"bsc-lineage", "BSC4_PREDECESSOR_LINEAGE"}, {"bsc-parent", "BSC4_PREDECESSOR_PARENT"}, {"bsc-parent1", "BSC4_PREDECESSOR_PARENT"}, {"bsc-parent2", "BSC4_PREDECESSOR_PARENT"}, {"bsc-lineage2", "BSC4_PREDECESSOR_LINEAGE"}, {"bsc-pred-tick-zero", "PANCAKE_LM_TICK_VALUES"},
	}
	for _, tc := range bscBad {
		for n := 0; n < 10; n++ {
			s := pancakeRandomGenerate(rng, bc.Config, pancakeRandomCloneCodes(bsc.Deployment), true, 700+n)
			s.bad = tc.name
			if tc.name == "config-required" {
				s.cfg.PancakeBscLm = nil
			}
			if tc.name == "raw-balance" {
				s.protocolFees0.SetInt64(1)
			}
			_, err, _ := pancakeRandomRead(s)
			if err == nil || err.Error() != tc.want {
				t.Fatalf("BSC %s case %d got %v want %s", tc.name, n, err, tc.want)
			}
		}
	}
}
