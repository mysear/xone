package domain

import (
	"encoding/hex"
	"errors"
	"math/big"
	"sort"
	"strings"
)

const PancakeBscV3Factory = "0x0bfbcf9fa4f9c56b0f40a671ad40e0805a091865"
const PancakeBscV3FactoryCodeSHA256 = "d897214b5c44a04cf1e9be8546eaa60afd4bf29ad9ab17c16db40fa6c2c89d00"

const MinV3Tick int32 = -887272
const MaxV3Tick int32 = 887272

type V3BitmapWord struct {
	WordPos int32  `json:"word_pos"`
	Bitmap  Amount `json:"bitmap"`
}
type V3Tick struct {
	Tick           int32  `json:"tick"`
	LiquidityGross Amount `json:"liquidity_gross"`
	LiquidityNet   string `json:"liquidity_net"`
}
type V3TickFeeGrowth struct {
	Tick                  int32  `json:"tick"`
	FeeGrowthOutside0X128 Amount `json:"fee_growth_outside0_x128"`
	FeeGrowthOutside1X128 Amount `json:"fee_growth_outside1_x128"`
}
type V3SwapFeeState struct {
	FeeGrowthGlobal0X128 Amount            `json:"fee_growth_global0_x128"`
	FeeGrowthGlobal1X128 Amount            `json:"fee_growth_global1_x128"`
	ProtocolFees0        Amount            `json:"protocol_fees0"`
	ProtocolFees1        Amount            `json:"protocol_fees1"`
	Ticks                []V3TickFeeGrowth `json:"ticks"`
}
type V3State struct {
	Implementation           string         `json:"implementation,omitempty"`
	ImplementationCodeSHA256 string         `json:"implementation_code_sha256,omitempty"`
	FactoryCodeSHA256        string         `json:"factory_code_sha256,omitempty"`
	FeeProtocol              uint32         `json:"fee_protocol,omitempty"`
	SqrtPriceX96             Amount         `json:"sqrt_price_x96"`
	Tick                     int32          `json:"tick"`
	Liquidity                Amount         `json:"liquidity"`
	TickSpacing              int32          `json:"tick_spacing"`
	Factory                  string         `json:"factory"`
	CodeSHA256               string         `json:"code_sha256"`
	MaxSteps                 uint32         `json:"max_steps"`
	TickWords                []V3BitmapWord `json:"tick_words"`
	Ticks                    []V3Tick       `json:"ticks"`

	SwapFees *V3SwapFeeState `json:"swap_fees,omitempty"`
	Oracle   *V3OracleState  `json:"oracle,omitempty"`
}

func (v *V3State) CoversPositionTick(tick int32) bool {
	if v.TickSpacing <= 0 || tick%v.TickSpacing != 0 {
		return false
	}
	word := (tick / v.TickSpacing) >> 8
	i := sort.Search(len(v.TickWords), func(i int) bool { return v.TickWords[i].WordPos >= word })
	return i < len(v.TickWords) && v.TickWords[i].WordPos == word
}

type V3TickLiquidity struct {
	gross, net big.Int
}

func (v *V3State) PositionTickLiquidity(tick int32) (*V3TickLiquidity, error) {
	liquidity := new(V3TickLiquidity)
	i := sort.Search(len(v.Ticks), func(i int) bool { return v.Ticks[i].Tick >= tick })
	if i == len(v.Ticks) || v.Ticks[i].Tick != tick {
		return liquidity, nil
	}
	row := v.Ticks[i]
	net, err := ParseLiquidityNet(row.LiquidityNet)
	if err != nil {
		return nil, err
	}
	liquidity.gross.Set(row.LiquidityGross.Big())
	liquidity.net.Set(net)
	return liquidity, nil
}

func (v *V3TickLiquidity) Apply(delta *big.Int, upper bool) bool {
	v.gross.Add(&v.gross, delta)
	if upper {
		v.net.Sub(&v.net, delta)
	} else {
		v.net.Add(&v.net, delta)
	}
	// big.Int.BitLen measures the magnitude. The signed lower bound
	// -2^127 is the only valid int128 with a 128-bit magnitude.
	netFits := v.net.BitLen() < 128 ||
		(v.net.Sign() < 0 && v.net.BitLen() == 128 && v.net.TrailingZeroBits() == 127)
	return v.gross.Sign() >= 0 && v.gross.BitLen() <= 128 && v.net.CmpAbs(&v.gross) <= 0 && netFits
}

func (v *V3TickLiquidity) Matches(state *V3State, tick int32) (bool, error) {
	actual, err := state.PositionTickLiquidity(tick)
	if err != nil {
		return false, err
	}
	return v.gross.Cmp(&actual.gross) == 0 && v.net.Cmp(&actual.net) == 0, nil
}

func (v *V3TickLiquidity) Initialized() bool {
	return v.gross.Sign() > 0
}

func (v *V3TickLiquidity) Cross(active *big.Int, zeroForOne bool) {
	if zeroForOne {
		active.Sub(active, &v.net)
	} else {
		active.Add(active, &v.net)
	}
}

func (p Pool) ConcentratedCore() *V3State {
	switch {
	case p.PancakeBscLm != nil:
		return p.PancakeBscLm.Ledger.Core
	case p.PancakeLm != nil:
		return p.PancakeLm.Core
	case p.SlipstreamContext != nil:
		return p.SlipstreamContext.Core
	default:
		return p.V3
	}
}

var v3Factors = []string{"fffcb933bd6fad37aa2d162d1a594001", "fff97272373d413259a46990580e213a", "fff2e50f5f656932ef12357cf3c7fdcc", "ffe5caca7e10e4e61c3624eaa0941cd0", "ffcb9843d60f6159c9db58835c926644", "ff973b41fa98c081472e6896dfb254c0", "ff2ea16466c96a3843ec78b326b52861", "fe5dee046a99a2a811c461f1969c3053", "fcbe86c7900a88aedcffc83b479aa3a4", "f987a7253ac413176f2b074cf7815e54", "f3392b0822b70005940c7a398e4b70f3", "e7159475a2c29b7443b29c7fa6e889d9", "d097f3bdfd2022b8845ad8f792aa5825", "a9f746462d870fdf8a65dc1f90e061e5", "70d869a156d2a1b890bb3df62baf32f7", "31be135f97d08fd981231505542fcfa6", "9aa508b5b7a84e1c677de54f3e99bc9", "5d6af8dedb81196699c329225ee604", "2216e584f5fa1ea926041bedfe98", "48a170391f7dc42444e8fa2"}

// sqrt(1.0001^tick) in Q64.96, using the protocol's Q128.128
// mathematical constants and final upward conversion. No floating point.
func SqrtRatioAtTick(tick int32) (*big.Int, error) {
	if tick < MinV3Tick || tick > MaxV3Tick {
		return nil, errors.New("V3_TICK_RANGE")
	}
	abs := tick
	if abs < 0 {
		abs = -abs
	}
	ratio := new(big.Int).Lsh(big.NewInt(1), 128)
	for i, c := range v3Factors {
		if uint32(abs)&(1<<i) != 0 {
			factor, _ := new(big.Int).SetString(c, 16)
			ratio.Rsh(new(big.Int).Mul(ratio, factor), 128)
		}
	}
	if tick > 0 {
		max := new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 256), big.NewInt(1))
		ratio.Quo(max, ratio)
	}
	rem := new(big.Int).And(new(big.Int).Set(ratio), new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 32), big.NewInt(1)))
	ratio.Rsh(ratio, 32)
	if rem.Sign() != 0 {
		ratio.Add(ratio, big.NewInt(1))
	}
	return ratio, nil
}
func ParseLiquidityNet(s string) (*big.Int, error) {
	n, ok := new(big.Int).SetString(s, 10)
	min := new(big.Int).Neg(new(big.Int).Lsh(big.NewInt(1), 127))
	max := new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 127), big.NewInt(1))
	if !ok || n.String() != s || n.Cmp(min) < 0 || n.Cmp(max) > 0 {
		return nil, errors.New("V3_LIQUIDITY_NET_WIDTH")
	}
	return n, nil
}

// ValidateV3PriceTick checks the price interval, including the upper
// boundary reported after a zero-for-one tick crossing.
func ValidateV3PriceTick(price *big.Int, tick int32) error {
	if tick < MinV3Tick || tick >= MaxV3Tick {
		return errors.New("V3_TICK_RANGE")
	}
	lower, _ := SqrtRatioAtTick(tick)
	upper, _ := SqrtRatioAtTick(tick + 1)
	min, _ := SqrtRatioAtTick(MinV3Tick)
	max, _ := SqrtRatioAtTick(MaxV3Tick)
	if price.Cmp(lower) < 0 || price.Cmp(upper) > 0 || price.Cmp(min) < 0 || price.Cmp(max) >= 0 {
		return errors.New("V3_PRICE_TICK_MISMATCH")
	}
	return nil
}

func V3MaxLiquidityPerTick(spacing int32) (*big.Int, error) {
	if spacing <= 0 || spacing >= 16384 {
		return nil, errors.New("V3_STATE_LIMIT")
	}
	numTicks := (MaxV3Tick/spacing - MinV3Tick/spacing) + 1
	maxUint128 := new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 128), big.NewInt(1))
	return maxUint128.Quo(maxUint128, big.NewInt(int64(numTicks))), nil
}

// V3BitmapTicks expands one word, rejecting initialized ticks outside the protocol range.
func V3BitmapTicks(wordPos, spacing int32, bitmap *big.Int) ([]int32, error) {
	if bitmap.Sign() < 0 || bitmap.BitLen() > 256 || spacing <= 0 {
		return nil, errors.New("V3_BITMAP_WORD")
	}
	var ticks []int32
	for bit := 0; bit < bitmap.BitLen(); bit++ {
		if bitmap.Bit(bit) == 0 {
			continue
		}
		tick := (int64(wordPos)*256 + int64(bit)) * int64(spacing)
		if tick < int64(MinV3Tick) || tick > int64(MaxV3Tick) {
			return nil, errors.New("V3_BITMAP_TICK_RANGE")
		}
		ticks = append(ticks, int32(tick))
	}
	return ticks, nil
}

func (v V3State) Validate() error {
	if v.FactoryCodeSHA256 != "" {
		if e := ValidateEVMIdentity(v.Factory, v.FactoryCodeSHA256); e != nil {
			return e
		}
	}
	if v.Implementation != "" {
		if e := ValidateEVMIdentity(v.Implementation, v.ImplementationCodeSHA256); e != nil {
			return e
		}
	} else if v.ImplementationCodeSHA256 != "" {
		return errors.New("V3_IMPLEMENTATION_IDENTITY")
	}
	if v.Tick < MinV3Tick || v.Tick >= MaxV3Tick || v.TickSpacing <= 0 || v.TickSpacing >= 16384 || v.MaxSteps == 0 || v.MaxSteps > 8192 || len(v.TickWords) == 0 || len(v.TickWords) > 33 || len(v.Ticks) > 4096 {
		return errors.New("V3_STATE_LIMIT")
	}
	if _, e := hex.DecodeString(v.CodeSHA256); e != nil || len(v.CodeSHA256) != 64 || v.CodeSHA256 != strings.ToLower(v.CodeSHA256) {
		return errors.New("V3_CODE_IDENTITY")
	}
	if !strings.HasPrefix(v.Factory, "0x") || len(v.Factory) != 42 || v.Factory != strings.ToLower(v.Factory) {
		return errors.New("V3_FACTORY_IDENTITY")
	}
	if _, e := hex.DecodeString(v.Factory[2:]); e != nil {
		return errors.New("V3_FACTORY_IDENTITY")
	}
	price, e := ParseAmount(string(v.SqrtPriceX96))
	if e != nil || price.Big().BitLen() > 160 || price.Big().Sign() == 0 {
		return errors.New("V3_PRICE_WIDTH")
	}
	liquidity, e := ParseAmount(string(v.Liquidity))
	if e != nil || liquidity.Big().BitLen() > 128 {
		return errors.New("V3_LIQUIDITY_WIDTH")
	}
	if e = ValidateV3PriceTick(price.Big(), v.Tick); e != nil {
		return e
	}
	expected := []int32{}
	for i, w := range v.TickWords {
		if w.WordPos < -32768 || w.WordPos > 32767 || i > 0 && w.WordPos != v.TickWords[i-1].WordPos+1 {
			return errors.New("V3_BITMAP_SEQUENCE")
		}
		bitmap, e := ParseAmount(string(w.Bitmap))
		if e != nil {
			return e
		}
		ticks, e := V3BitmapTicks(w.WordPos, v.TickSpacing, bitmap.Big())
		if e != nil {
			return e
		}
		expected = append(expected, ticks...)
	}
	lo := int64(v.TickWords[0].WordPos) * 256 * int64(v.TickSpacing)
	hi := (int64(v.TickWords[len(v.TickWords)-1].WordPos) + 1) * 256 * int64(v.TickSpacing)
	if int64(v.Tick) < lo-1 || int64(v.Tick) >= hi {
		return errors.New("V3_CURRENT_TICK_UNPROVEN")
	}
	if len(expected) != len(v.Ticks) {
		return errors.New("V3_INCOMPLETE_TICKS")
	}
	if v.Oracle != nil {
		if err := v.Oracle.validate(v.Ticks); err != nil {
			return err
		}
	}
	if fees := v.SwapFees; fees != nil {
		if len(fees.Ticks) != len(v.Ticks) {
			return errors.New("V3_SWAP_FEE_TICKS")
		}
		for _, value := range [...]Amount{fees.FeeGrowthGlobal0X128, fees.FeeGrowthGlobal1X128} {
			if _, e := ParseAmount(string(value)); e != nil {
				return errors.New("V3_SWAP_FEE_GROWTH")
			}
		}
		for _, value := range [...]Amount{fees.ProtocolFees0, fees.ProtocolFees1} {
			amount, e := ParseAmount(string(value))
			if e != nil || amount.Big().BitLen() > 128 {
				return errors.New("V3_SWAP_PROTOCOL_FEES")
			}
		}
		for i, row := range fees.Ticks {
			if row.Tick != v.Ticks[i].Tick {
				return errors.New("V3_SWAP_FEE_TICKS")
			}
			for _, value := range [...]Amount{row.FeeGrowthOutside0X128, row.FeeGrowthOutside1X128} {
				if _, e := ParseAmount(string(value)); e != nil {
					return errors.New("V3_SWAP_FEE_GROWTH")
				}
			}
		}
	}
	maxGross, e := V3MaxLiquidityPerTick(v.TickSpacing)
	if e != nil {
		return e
	}
	var window liquidityWindow
	for i, t := range v.Ticks {
		if t.Tick != expected[i] {
			return errors.New("V3_INCOMPLETE_TICKS")
		}
		gross, e := ParseAmount(string(t.LiquidityGross))
		if e != nil || gross.Big().Sign() == 0 || gross.Big().Cmp(maxGross) > 0 {
			return errors.New("V3_TICK_GROSS")
		}
		net, e := ParseLiquidityNet(t.LiquidityNet)
		if e != nil {
			return e
		}
		if new(big.Int).Abs(net).Cmp(gross.Big()) > 0 {
			return errors.New("V3_TICK_NET")
		}
		window.add(net, t.Tick <= v.Tick)
	}
	return window.validate(liquidity.Big(), v.TickSpacing, lo, hi, "V3_WINDOW_LIQUIDITY", "V3_BOUNDARY_LIQUIDITY")
}

func (p Pool) validateV3SwapStateProfile() error {
	v := p.V3
	if v == nil || (v.SwapFees == nil && v.Oracle == nil) {
		return nil
	}
	switch p.Protocol {
	case "uniswap-v3":
		if v.SwapFees != nil {
			for _, rate := range [...]uint32{v.FeeProtocol & 15, v.FeeProtocol >> 4} {
				if rate != 0 && (rate < 4 || rate > 10) {
					return errors.New("V3_PROTOCOL_FEE_RANGE")
				}
			}
		}
	case "pancake-v3":
		if p.ChainKey != "evm:56" || v.Factory != PancakeBscV3Factory || v.FactoryCodeSHA256 != PancakeBscV3FactoryCodeSHA256 || v.Implementation != "" || v.ImplementationCodeSHA256 != "" {
			return errors.New("V3_PANCAKE_SWAP_STATE_DEPLOYMENT")
		}
		for _, rate := range [...]uint32{v.FeeProtocol & 65535, v.FeeProtocol >> 16} {
			if rate != 0 && (rate < 1000 || rate > 4000) {
				return errors.New("V3_PROTOCOL_FEE_RANGE")
			}
		}
	default:
		if v.SwapFees != nil {
			return errors.New("V3_SWAP_FEE_SCOPE")
		}
		return errors.New("V3_ORACLE_SCOPE")
	}
	return nil
}

type liquidityWindow struct {
	prefix, active, minimum, maximum big.Int
}

func (w *liquidityWindow) add(net *big.Int, active bool) {
	w.prefix.Add(&w.prefix, net)
	if active {
		w.active.Set(&w.prefix)
	}
	if w.prefix.Cmp(&w.minimum) < 0 {
		w.minimum.Set(&w.prefix)
	}
	if w.prefix.Cmp(&w.maximum) > 0 {
		w.maximum.Set(&w.prefix)
	}
}

func (w *liquidityWindow) validate(liquidity *big.Int, spacing int32, lo, hi int64, windowCode, boundaryCode string) error {
	base := new(big.Int).Sub(liquidity, &w.active)
	if new(big.Int).Add(&w.minimum, base).Sign() < 0 ||
		new(big.Int).Add(&w.maximum, base).BitLen() > 128 {
		return errors.New(windowCode)
	}
	// Outside the outermost usable ticks no position can remain active.
	minUsable := int64(MinV3Tick / spacing * spacing)
	maxUsable := int64(MaxV3Tick / spacing * spacing)
	if lo <= minUsable && base.Sign() != 0 ||
		hi > maxUsable && new(big.Int).Add(&w.prefix, base).Sign() != 0 {
		return errors.New(boundaryCode)
	}
	return nil
}

func (p Pool) Clone() Pool {
	if p.PancakeBscLm != nil {
		s := p.PancakeBscLm.Clone()
		p.PancakeBscLm = &s
	}
	if p.PancakeLm != nil {
		s := p.PancakeLm.Clone()
		p.PancakeLm = &s
	}
	if p.SlipstreamContext != nil {
		s := p.SlipstreamContext.Clone()
		p.SlipstreamContext = &s
	}
	if p.Lfj != nil {
		s := p.Lfj.Clone()
		p.Lfj = &s
	}
	if p.InfinityBin != nil {
		c := p.InfinityBin.Clone()
		c.TreeLevel1 = append([]InfinityBinTreeWord{}, c.TreeLevel1...)
		c.TreeLevel2 = append([]InfinityBinTreeWord{}, c.TreeLevel2...)
		c.Bins = append([]InfinityBinEntry{}, c.Bins...)
		p.InfinityBin = &c
	}
	if p.RaydiumCLMM != nil {
		c := *p.RaydiumCLMM
		c.RewardInfos = append([]RaydiumCLMMRewardInfo(nil), c.RewardInfos...)
		if c.DynamicFee != nil {
			d := *c.DynamicFee
			c.DynamicFee = &d
		}
		c.Bitmap = append([]uint64{}, c.Bitmap...)
		if c.BitmapExtension != nil {
			e := *c.BitmapExtension
			e.Positive = append([]uint64{}, e.Positive...)
			e.Negative = append([]uint64{}, e.Negative...)
			c.BitmapExtension = &e
		}
		c.Observations = append([]RaydiumCLMMObservation{}, c.Observations...)
		c.TickArrays = append([]RaydiumCLMMArray{}, c.TickArrays...)
		for i := range c.TickArrays {
			c.TickArrays[i].Ticks = append([]RaydiumCLMMTick{}, c.TickArrays[i].Ticks...)
			for j := range c.TickArrays[i].Ticks {
				c.TickArrays[i].Ticks[j].RewardGrowthsOutside = append([]Amount(nil), c.TickArrays[i].Ticks[j].RewardGrowthsOutside...)
				if orders := c.TickArrays[i].Ticks[j].LimitOrders; orders != nil {
					cloned := *orders
					c.TickArrays[i].Ticks[j].LimitOrders = &cloned
				}
			}
		}
		p.RaydiumCLMM = &c
	}
	if p.OrcaWhirlpool != nil {
		c := *p.OrcaWhirlpool
		if c.Token2022 != nil {
			tokens := *c.Token2022
			if tokens.Token0 != nil {
				asset := *tokens.Token0
				tokens.Token0 = &asset
			}
			if tokens.Token1 != nil {
				asset := *tokens.Token1
				tokens.Token1 = &asset
			}
			c.Token2022 = &tokens
		}
		if c.Adaptive != nil {
			a := *c.Adaptive
			a.ConstantsReserved = append([]uint32(nil), a.ConstantsReserved...)
			a.VariablesReserved = append([]uint32(nil), a.VariablesReserved...)
			a.Reserved = append([]uint32(nil), a.Reserved...)
			c.Adaptive = &a
		}
		c.RewardInfos = append([]OrcaRewardInfo(nil), c.RewardInfos...)
		for i := range c.RewardInfos {
			c.RewardInfos[i].Extension = append([]uint32(nil), c.RewardInfos[i].Extension...)
		}
		c.TickArrays = append([]OrcaTickArray{}, c.TickArrays...)
		for i := range c.TickArrays {
			c.TickArrays[i].Ticks = append([]OrcaTick{}, c.TickArrays[i].Ticks...)
			for j := range c.TickArrays[i].Ticks {
				c.TickArrays[i].Ticks[j].RewardGrowthsOutside = append([]Amount(nil), c.TickArrays[i].Ticks[j].RewardGrowthsOutside...)
			}
		}
		p.OrcaWhirlpool = &c
	}
	if p.RaydiumCPMM != nil {
		state := *p.RaydiumCPMM
		if state.Observation != nil {
			observation := *state.Observation
			observation.Entries = append([]RaydiumCPMMObservation(nil), observation.Entries...)
			state.Observation = &observation
		}
		p.RaydiumCPMM = &state
	}
	if p.SingletonCL != nil {
		c := *p.SingletonCL
		c.Core.TickWords = append([]V3BitmapWord{}, c.Core.TickWords...)
		c.Core.Ticks = append([]V3Tick{}, c.Core.Ticks...)
		p.SingletonCL = &c
	}

	if p.SingletonAdvanced != nil {
		c := *p.SingletonAdvanced
		c.Snapshot.Core.TickWords = append([]V3BitmapWord(nil), c.Snapshot.Core.TickWords...)
		c.Snapshot.Core.Ticks = append([]V3Tick(nil), c.Snapshot.Core.Ticks...)
		p.SingletonAdvanced = &c
	}
	if p.MultiAsset != nil {
		c := *p.MultiAsset
		if c.ComposableV6 != nil {
			v6 := *c.ComposableV6
			v6.RateCaches = append([]BalancerComposableV6RateCache(nil), v6.RateCaches...)
			if v6.RateSnapshotTimestamp != nil {
				stamp := *v6.RateSnapshotTimestamp
				v6.RateSnapshotTimestamp = &stamp
			}
			c.ComposableV6 = &v6
		}
		if c.ManagedV2 != nil {
			m := *c.ManagedV2
			if m.ExecutionContext != nil {
				context := *m.ExecutionContext
				m.ExecutionContext = &context
			}
			if m.CircuitBreakers != nil {
				circuit := *m.CircuitBreakers
				circuit.Tokens = append([]ManagedV2CircuitToken{}, circuit.Tokens...)
				m.CircuitBreakers = &circuit
			}
			if m.BPT != nil {
				bpt := *m.BPT
				bpt.AllowlistMembers = append([]ManagedV2AllowlistMember{}, bpt.AllowlistMembers...)
				m.BPT = &bpt
			}
			if m.Schedule != nil {
				schedule := *m.Schedule
				schedule.Tokens = append([]ManagedV2ScheduledToken{}, schedule.Tokens...)
				m.Schedule = &schedule
			}
			m.Dependencies = append([]ManagedV2Dependency{}, m.Dependencies...)
			m.TokenInfo = append([]ManagedV2TokenInfo{}, m.TokenInfo...)
			c.ManagedV2 = &m
		}
		if c.ManagedFees != nil {
			fees := *c.ManagedFees
			c.ManagedFees = &fees
		}
		if c.CurveCrypto != nil {
			crypto := *c.CurveCrypto
			crypto.RawBalances = append([]Amount{}, crypto.RawBalances...)
			if crypto.Ramp != nil {
				ramp := *crypto.Ramp
				crypto.Ramp = &ramp
			}
			c.CurveCrypto = &crypto
		}
		if c.CurveMeta != nil {
			meta := *c.CurveMeta
			meta.StoredBalances = append([]Amount{}, meta.StoredBalances...)
			meta.AdminBalances = append([]Amount{}, meta.AdminBalances...)
			if meta.BasePoolState != nil {
				base := *meta.BasePoolState
				base.Balances = append([]Amount{}, base.Balances...)
				base.AdminBalances = append([]Amount{}, base.AdminBalances...)
				base.Rates = append([]Amount{}, base.Rates...)
				meta.BasePoolState = &base
			}
			c.CurveMeta = &meta
		}
		if c.CurveNG != nil {
			ng := *c.CurveNG
			ng.StoredBalances = append([]Amount{}, ng.StoredBalances...)
			ng.AdminBalances = append([]Amount{}, ng.AdminBalances...)
			ng.LastPricesPacked = append([]Amount{}, ng.LastPricesPacked...)
			ng.Erc4626Rates = append([]CurveNGErc4626Rate(nil), ng.Erc4626Rates...)
			ng.OracleRates = append([]CurveNGOracleRate(nil), ng.OracleRates...)
			ng.RebasingTokenIndices = append([]uint32(nil), ng.RebasingTokenIndices...)
			ng.LiveBalances = append([]Amount(nil), ng.LiveBalances...)
			if ng.StLinkShares != nil {
				shares := *ng.StLinkShares
				ng.StLinkShares = &shares
			}
			c.CurveNG = &ng
		}
		c.Assets = append([]MultiAsset(nil), c.Assets...)
		c.Weights = append([]Amount{}, c.Weights...)
		p.MultiAsset = &c
	}
	if p.Weighted != nil {
		copy := *p.Weighted
		p.Weighted = &copy
	}
	if p.Stable != nil {
		copy := *p.Stable
		p.Stable = &copy
	}
	if p.V2 != nil {
		copy := *p.V2
		if copy.Swap != nil {
			state := *copy.Swap
			copy.Swap = &state
		}
		p.V2 = &copy
	}
	if p.V3 != nil {
		copy := *p.V3
		copy.TickWords = append([]V3BitmapWord{}, p.V3.TickWords...)
		copy.Ticks = append([]V3Tick{}, p.V3.Ticks...)
		if copy.SwapFees != nil {
			fees := *copy.SwapFees
			fees.Ticks = append([]V3TickFeeGrowth{}, fees.Ticks...)
			copy.SwapFees = &fees
		}
		if copy.Oracle != nil {
			oracle := *copy.Oracle
			oracle.Ticks = append([]V3TickOracle{}, oracle.Ticks...)
			copy.Oracle = &oracle
		}
		p.V3 = &copy
	}
	return p
}
