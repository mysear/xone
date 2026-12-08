package evm

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"iter"
	"math/big"
	"strings"

	"github.com/ethereum/go-ethereum/crypto"
	"golang.org/x/sync/errgroup"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

var ErrV3PoolUninitialized = errors.New("V3_POOL_UNINITIALIZED")

type v3CatalogCandidateKey struct{}

var (
	v3InitializeTopic = crypto.Keccak256Hash([]byte("Initialize(uint160,int24)")).Hex()
	v3MintTopic       = crypto.Keccak256Hash([]byte("Mint(address,address,int24,int24,uint128,uint256,uint256)")).Hex()
	v3BurnTopic       = crypto.Keccak256Hash([]byte("Burn(address,int24,int24,uint128,uint256,uint256)")).Hex()
)

type v3ReceiptReplay struct {
	topic     string
	spacing   int32
	price     *big.Int
	tick      int32
	liquidity *big.Int
	// Once an event proves the pool was live, Initialize cannot appear again.
	positionSeen bool
}

// Replay consecutive receipt events through the same path for live reads and
// historical evidence. A pool becomes anchored at its first Initialize or Swap.
func replayV3ReceiptEvents(ctx context.Context, logs iter.Seq2[uint64, Log], scope map[string]*v3ReceiptReplay) error {
	if len(scope) == 0 {
		return nil
	}
	for _, log := range logs {
		if err := ctx.Err(); err != nil {
			return err
		}
		state := scope[strings.ToLower(log.Address)]
		if state == nil || len(log.Topics) == 0 {
			continue
		}
		switch topic := strings.ToLower(log.Topics[0]); topic {
		case v3InitializeTopic, state.topic:
			if err := state.applyPrice(log, topic); err != nil {
				return err
			}
		case v3MintTopic, v3BurnTopic:
			mint := topic == v3MintTopic
			bounds, raw, amount, err := decodeV3LiquidityWords(log, mint)
			if err != nil {
				return err
			}
			if !v3EventAddress(log.Topics[1]) || mint && hex.EncodeToString(raw[:12]) != strings.Repeat("0", 24) {
				return errors.New("V3_LIQUIDITY_EVENT_ABI_ADDRESS")
			}
			if state.spacing > 0 && (bounds[0]%state.spacing != 0 || bounds[1]%state.spacing != 0) {
				return errors.New("V3_LIQUIDITY_EVENT_TICK_SPACING")
			}
			state.positionSeen = true
			if state.price != nil {
				if err := applyV3LiquidityEvent(bounds, amount, mint, state.tick, state.liquidity); err != nil {
					return err
				}
			}
		}
	}
	return ctx.Err()
}

func v3EventAddress(topic string) bool {
	return receiptHex(topic, 32) && topic[2:26] == strings.Repeat("0", 24)
}

func (s *v3ReceiptReplay) applyPrice(log Log, topic string) error {
	initialize := topic == v3InitializeTopic
	size, topics, priceOffset, tickOffset := 160, 3, 64, 128
	if initialize {
		size, topics, priceOffset, tickOffset = 64, 1, 0, 32
	} else if topic == pancakeV3SwapTopic {
		size = 224
	}
	if len(log.Topics) != topics || !receiptHex(log.Data, size) {
		return errors.New("V3_PRICE_EVENT_ABI")
	}
	if !initialize && (!v3EventAddress(log.Topics[1]) || !v3EventAddress(log.Topics[2])) {
		return errors.New("V3_SWAP_EVENT_ABI_ADDRESS")
	}
	raw, err := hex.DecodeString(log.Data[2:])
	if err != nil {
		return err
	}
	price, err := wordUint(raw[priceOffset:priceOffset+32], 160)
	if err != nil {
		return err
	}
	tickValue, err := wordInt(raw[tickOffset:tickOffset+32], 24)
	if err != nil {
		return err
	}
	tick := int32(tickValue.Int64())
	if err := domain.ValidateV3PriceTick(price, tick); err != nil {
		return err
	}
	liquidity := new(big.Int)
	if initialize {
		upper, _ := domain.SqrtRatioAtTick(tick + 1)
		if s.price != nil || s.positionSeen || price.Cmp(upper) == 0 {
			return errors.New("V3_INITIALIZE_EVENT_SEQUENCE")
		}
	} else {
		amounts, err := decodeSwapAmounts(raw, topic)
		if err != nil {
			return err
		}
		liquidity, err = wordUint(raw[96:128], 128)
		if err != nil {
			return err
		}
		if s.price != nil {
			direction := price.Cmp(s.price)
			if direction == 0 {
				if amounts[2] != "0" || amounts[3] != "0" {
					return errors.New("V3_SWAP_EVENT_OUTPUT_WITHOUT_PRICE_CHANGE")
				}
				direction = int(tick - s.tick)
			}
			if direction < 0 && (amounts[1] != "0" || amounts[2] != "0") ||
				direction > 0 && (amounts[0] != "0" || amounts[3] != "0") {
				return errors.New("V3_SWAP_EVENT_PRICE_DIRECTION")
			}
			if sameV3TickBucket(s.tick, tick, s.spacing) && liquidity.Cmp(s.liquidity) != 0 {
				return errors.New("V3_SWAP_EVENT_ACTIVE_LIQUIDITY")
			}
		}
	}
	s.price, s.tick, s.liquidity = price, tick, liquidity
	return nil
}

func sameV3TickBucket(before, after, spacing int32) bool {
	if spacing <= 0 {
		return before == after
	}
	bucket := func(tick int32) int32 {
		if tick%spacing < 0 {
			return tick/spacing - 1
		}
		return tick / spacing
	}
	return bucket(before) == bucket(after)
}

func verifyV3PriceEvents(ctx context.Context, logs iter.Seq2[uint64, Log], pools []domain.Pool) error {
	scope := make(map[string]*v3ReceiptReplay)
	for _, pool := range pools {
		core := pool.ConcentratedCore()
		if core == nil {
			continue
		}
		topic := v3SwapTopic
		if pool.PancakeBscLm != nil || pool.PancakeLm != nil || pool.Protocol == "pancake-v3" {
			topic = pancakeV3SwapTopic
		}
		scope[pool.PoolID] = &v3ReceiptReplay{topic: topic, spacing: core.TickSpacing}
	}
	if err := replayV3ReceiptEvents(ctx, logs, scope); err != nil {
		return err
	}
	for _, pool := range pools {
		if state := scope[pool.PoolID]; state != nil && state.price != nil {
			core := pool.ConcentratedCore()
			if state.price.Cmp(core.SqrtPriceX96.Big()) != 0 || state.tick != core.Tick {
				return errors.New("V3_PRICE_EVENT_MISMATCH")
			}
			if state.liquidity.Cmp(core.Liquidity.Big()) != 0 {
				return errors.New("V3_ACTIVE_LIQUIDITY_MISMATCH")
			}
		}
	}
	return ctx.Err()
}

func verifyReceiptPoolTransitions(ctx context.Context, chain config.Chain, groups ...[]Receipt) error {
	if err := verifyCompleteV2ReceiptTransitions(ctx, chain.Pools, groups...); err != nil {
		return err
	}
	scope := make(map[string]*v3ReceiptReplay)
	for _, pool := range chain.Pools {
		topic := v3SwapTopic
		if pancakeV3FactPool(pool) {
			topic = pancakeV3SwapTopic
		} else if !uniswapV3FactPool(pool) && !slipstreamFactPool(chain.Key, pool) {
			continue
		}
		scope[strings.ToLower(pool.ID)] = &v3ReceiptReplay{topic: topic}
	}
	return replayV3ReceiptEvents(ctx, qualifiedLogStream(groups...), scope)
}

func decodeV3LiquidityWords(log Log, mint bool) ([2]int32, []byte, *big.Int, error) {
	var bounds [2]int32
	offset := 0
	if mint {
		offset = 32 // Mint has a non-indexed sender before the liquidity amount.
	}
	if len(log.Topics) != 4 || !singletonHex(log.Topics[2], 32) ||
		!singletonHex(log.Topics[3], 32) || !singletonHex(log.Data, offset+96) {
		return bounds, nil, nil, errors.New("V3_LIQUIDITY_EVENT_ABI")
	}
	for i := range bounds {
		raw, err := hex.DecodeString(log.Topics[i+2][2:])
		if err != nil {
			return bounds, nil, nil, err
		}
		value, err := wordInt(raw, 24)
		if err != nil {
			return bounds, nil, nil, err
		}
		bounds[i] = int32(value.Int64())
	}
	if bounds[0] < domain.MinV3Tick || bounds[1] > domain.MaxV3Tick || bounds[0] >= bounds[1] {
		return bounds, nil, nil, errors.New("V3_LIQUIDITY_EVENT_RANGE")
	}
	raw, err := hex.DecodeString(log.Data[2:])
	if err != nil {
		return bounds, nil, nil, err
	}
	amount, err := wordUint(raw[offset:offset+32], 128)
	return bounds, raw, amount, err
}

func applyV3LiquidityEvent(bounds [2]int32, amount *big.Int, mint bool, tick int32, liquidity *big.Int) error {
	if bounds[0] <= tick && tick < bounds[1] {
		if mint {
			liquidity.Add(liquidity, amount)
		} else {
			liquidity.Sub(liquidity, amount)
		}
		if liquidity.Sign() < 0 || liquidity.BitLen() > 128 {
			return errors.New("V3_ACTIVE_LIQUIDITY_WIDTH")
		}
	}
	return nil
}

func wordUint(b []byte, bits int) (*big.Int, error) {
	if len(b) != 32 {
		return nil, errors.New("V3_ABI_WORD")
	}
	n := new(big.Int).SetBytes(b)
	if n.BitLen() > bits {
		return nil, errors.New("V3_ABI_UNSIGNED_WIDTH")
	}
	return n, nil
}
func wordInt(b []byte, bits int) (*big.Int, error) {
	if len(b) != 32 {
		return nil, errors.New("V3_ABI_WORD")
	}
	n := new(big.Int).SetBytes(b)
	if b[0]&128 != 0 {
		n.Sub(n, new(big.Int).Lsh(big.NewInt(1), 256))
	}
	min := new(big.Int).Neg(new(big.Int).Lsh(big.NewInt(1), uint(bits-1)))
	max := new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), uint(bits-1)), big.NewInt(1))
	if n.Cmp(min) < 0 || n.Cmp(max) > 0 {
		return nil, errors.New("V3_ABI_SIGNED_WIDTH")
	}
	return n, nil
}
func signedArg(n int32) string {
	v := big.NewInt(int64(n))
	if n < 0 {
		v.Add(v, new(big.Int).Lsh(big.NewInt(1), 256))
	}
	return fmt.Sprintf("%064x", v)
}
func floorDiv(n, d int32) int32 {
	q := n / d
	if n < 0 && n%d != 0 {
		q--
	}
	return q
}

type v3ReadContext struct {
	expectedPancakeLm           string
	allowKnownSlipstreamModules bool
	origin                      string
	height                      uint64
	bankUnixTimestamp           uint64
}

func (a *Adapter) readV3Context(ctx context.Context, p config.PoolConfig, anchor map[string]any, options v3ReadContext) (domain.Pool, error) {
	if options.expectedPancakeLm != "" && (p.Protocol != "pancake-v3" || options.allowKnownSlipstreamModules) {
		return domain.Pool{}, errors.New("V3_PRIVATE_READ_CONTEXT")
	}
	if options.allowKnownSlipstreamModules && (p.Protocol != "aerodrome-slipstream" || domain.ValidateEVMAddress(options.origin) != nil) {
		return domain.Pool{}, errors.New("V3_PRIVATE_READ_CONTEXT")
	}

	invalid := func() (domain.Pool, error) { return domain.Pool{}, errors.New("V3_POOL_IDENTITY") }
	profile, known := domain.Protocol(p.Protocol)
	if !known || profile.Family != "v3" {
		return domain.Pool{}, errors.New("PROTOCOL_UNSUPPORTED")
	}
	v := p.V3
	if v == nil || v.TickWordRadius > 16 || v.TickReadConcurrency > 4 || v.TickReadBatchSize > rpc.MaxEthCallBatch || v.MaxInitializedTicks == 0 || v.MaxInitializedTicks > 4096 || v.MaxSteps == 0 || v.MaxSteps > 8192 {
		return domain.Pool{}, errors.New("V3_CONFIG_REQUIRED")
	}
	var code string
	if e := a.Client.Call(ctx, "eth_getCode", []any{p.ID, anchor}, &code); e != nil {
		return domain.Pool{}, e
	}
	raw, e := hex.DecodeString(strings.TrimPrefix(code, "0x"))
	if e != nil || len(raw) == 0 {
		return invalid()
	}
	h := sha256.Sum256(raw)
	if e = a.verifyClone(ctx, raw, v.ExpectedImplementation, v.ExpectedImplementationCodeSHA256, anchor); e != nil {
		return domain.Pool{}, e
	}
	if hex.EncodeToString(h[:]) != v.ExpectedCodeSHA256 {
		return domain.Pool{}, errors.New("V3_CODE_HASH_MISMATCH")
	}
	if strings.HasPrefix(code, "0x") {
		if err := a.nativeCode.at(ctx, anchor).remember(p.ID, v.ExpectedCodeSHA256, raw); err != nil {
			return domain.Pool{}, err
		}
	}
	reader := v3PoolReader{client: a.Client, address: p.ID, origin: options.origin, anchor: anchor}
	call := reader.call
	for _, item := range []struct{ selector, expected string }{{"0x0dfe1681", p.Token0}, {"0xd21220a7", p.Token1}, {"0xc45a0155", v.ExpectedFactory}} {
		_, e := reader.callValidated(ctx, item.selector, 1, func(b []byte) error {
			if strings.Trim(hex.EncodeToString(b[:12]), "0") != "" || "0x"+hex.EncodeToString(b[12:]) != item.expected {
				_, err := invalid()
				return err
			}
			return nil
		})
		if e != nil {
			return domain.Pool{}, e
		}
	}
	if v.ExpectedFactoryCodeSHA256 != "" || p.Protocol == "aerodrome-slipstream" {
		if dependency, err := a.verifyCode(ctx, v.ExpectedFactory, v.ExpectedFactoryCodeSHA256, anchor); err != nil || isStandardClone(dependency) {
			if err == nil {
				err = errors.New("STABLE_DEPENDENCY_PROXY_UNSUPPORTED")
			}
			return domain.Pool{}, err
		}
	}
	if p.Protocol == "aerodrome-slipstream" && !options.allowKnownSlipstreamModules {
		// The contextual reader validates its module dependencies before
		// calling this core reader. The static reader must establish their
		// absence before invoking the pool's fee getter.
		for _, selector := range []string{selectorSwapFeeModule, selectorUnstakedFeeModule} {
			module, e := a.stableCall(ctx, v.ExpectedFactory, selector, anchor, 1)
			if e != nil {
				return domain.Pool{}, e
			}
			if new(big.Int).SetBytes(module).Sign() != 0 {
				return domain.Pool{}, errors.New("SLIPSTREAM_FEE_MODULE_UNSUPPORTED")
			}
		}
	}
	var fee *big.Int
	_, e = reader.callValidated(ctx, "0xddca3f43", 1, func(b []byte) error {
		value, err := wordUint(b, 24)
		if err != nil || (p.Protocol != "aerodrome-slipstream" && value.Uint64() != p.FeeNumerator) ||
			p.FeeDenominator != 1000000 || value.Uint64() >= 1000000 ||
			p.Protocol == "aerodrome-slipstream" && value.Uint64() > 100000 {
			return errors.New("V3_FEE_MISMATCH")
		}
		fee = value
		return nil
	})
	if e != nil {
		return domain.Pool{}, e
	}
	var space int32
	_, e = reader.callValidated(ctx, "0xd0c93a7c", 1, func(b []byte) error {
		spacing, err := wordInt(b, 24)
		if err != nil || spacing.Sign() <= 0 || spacing.Int64() >= 16384 {
			return errors.New("V3_SPACING_MISMATCH")
		}
		space = int32(spacing.Int64())
		return nil
	})
	if e != nil {
		return domain.Pool{}, e
	}
	slotWords := 7
	if p.Protocol == "aerodrome-slipstream" {
		slotWords = 6
	}
	candidateSpacing, catalogCandidate := ctx.Value(v3CatalogCandidateKey{}).(int32)
	allowUninitialized := catalogCandidate && candidateSpacing > 0 && options.expectedPancakeLm == "" && (p.Protocol == "uniswap-v3" || p.Protocol == "pancake-v3")
	var price, tick *big.Int
	slot, e := reader.callValidated(ctx, "0x3850c7bd", slotWords, func(slot []byte) error {
		var err error
		price, err = wordUint(slot[:32], 160)
		if err != nil {
			return err
		}
		tick, err = wordInt(slot[32:64], 24)
		if err != nil {
			return errors.New("V3_TICK_RANGE")
		}
		if allowUninitialized && price.Sign() == 0 && bytes.Equal(slot, make([]byte, len(slot))) {
			return nil
		}
		if err = domain.ValidateV3PriceTick(price, int32(tick.Int64())); err != nil {
			return err
		}
		checks := []struct{ index, bits int }{{2, 16}, {3, 16}, {4, 16}, {5, profile.FeeProtocolBits}, {6, 1}}
		unlockedIndex := 6
		if slotWords == 6 {
			checks = []struct{ index, bits int }{{2, 16}, {3, 16}, {4, 16}, {5, 1}}
			unlockedIndex = 5
		}
		for _, check := range checks {
			if _, err = wordUint(slot[check.index*32:(check.index+1)*32], check.bits); err != nil {
				return err
			}
		}
		if slot[(unlockedIndex+1)*32-1] != 1 {
			return errors.New("V3_POOL_LOCKED")
		}
		return nil
	})
	if e != nil {
		return domain.Pool{}, e
	}
	b, e := call(ctx, "0x1a686502", 1)
	if e != nil {
		return domain.Pool{}, e
	}
	liquidity, e := wordUint(b, 128)
	if e != nil {
		return domain.Pool{}, e
	}
	feeProtocol := uint32(0)
	if p.Protocol != "aerodrome-slipstream" {
		feeProtocol = uint32(new(big.Int).SetBytes(slot[160:192]).Uint64())
	}
	if p.Protocol == "pancake-v3" {
		if feeProtocol&65535 > 10000 || feeProtocol>>16 > 10000 {
			return domain.Pool{}, errors.New("V3_PROTOCOL_FEE_RANGE")
		}
		lm, e := call(ctx, "0x540d4918", 1)
		if e != nil {
			return domain.Pool{}, e
		}
		pointer, e := wordUint(lm, 160)
		if e != nil {
			return domain.Pool{}, e
		}
		observed := fmt.Sprintf("0x%040x", pointer)
		expected := options.expectedPancakeLm
		code := "PANCAKE_LM_POINTER"
		if expected == "" {
			expected = domain.SingletonZeroAddress
			code = "PANCAKE_LM_POOL_UNSUPPORTED"
		}
		if observed != expected {
			return domain.Pool{}, &PancakeLmPointerError{PoolID: p.ID, code: code, observed: observed}
		}
	}
	state := &domain.V3State{Implementation: v.ExpectedImplementation, ImplementationCodeSHA256: v.ExpectedImplementationCodeSHA256, FactoryCodeSHA256: v.ExpectedFactoryCodeSHA256, FeeProtocol: feeProtocol, SqrtPriceX96: domain.Amount(price.String()), Tick: int32(tick.Int64()), Liquidity: domain.Amount(liquidity.String()), TickSpacing: space, Factory: v.ExpectedFactory, CodeSHA256: v.ExpectedCodeSHA256, MaxSteps: v.MaxSteps, TickWords: []domain.V3BitmapWord{}}
	pool := domain.Pool{ChainKey: a.Chain.Key, PoolID: p.ID, Protocol: p.Protocol, Token0: p.Token0, Token1: p.Token1, Reserve0: "0", Reserve1: "0", FeeNumerator: fee.Uint64(), FeeDenominator: 1000000, AdapterVersion: profile.AdapterVersion, TokenBehavior: "standard", V3: state}
	if price.Sign() == 0 {
		if space != candidateSpacing {
			return domain.Pool{}, errors.New("V3_SPACING_MISMATCH")
		}
		if liquidity.Sign() != 0 {
			return domain.Pool{}, errors.New("V3_UNINITIALIZED_LIQUIDITY")
		}
		return pool, ErrV3PoolUninitialized
	}
	center := floorDiv(floorDiv(state.Tick, space), 256)
	lower := center - int32(v.TickWordRadius)
	upper := center + int32(v.TickWordRadius)
	minWord := floorDiv(floorDiv(domain.MinV3Tick, space), 256)
	maxWord := floorDiv(floorDiv(domain.MaxV3Tick, space), 256)
	if lower < minWord {
		lower = minWord
	}
	if upper > maxWord {
		upper = maxWord
	}
	initialized := []int32{}
	for pos := lower; pos <= upper; pos++ {
		var ticks []int32
		b, e = reader.callValidated(ctx, "0x5339c296"+signedArg(pos), 1, func(word []byte) error {
			var err error
			ticks, err = domain.V3BitmapTicks(pos, space, new(big.Int).SetBytes(word))
			return err
		})
		if e != nil {
			return domain.Pool{}, e
		}
		bitmap := new(big.Int).SetBytes(b)
		state.TickWords = append(state.TickWords, domain.V3BitmapWord{WordPos: pos, Bitmap: domain.Amount(bitmap.String())})
		if len(initialized)+len(ticks) > int(v.MaxInitializedTicks) {
			return domain.Pool{}, errors.New("V3_INITIALIZED_TICK_BUDGET")
		}
		initialized = append(initialized, ticks...)
	}
	read, batchSize := reader.readTicks, v.TickReadBatchSize
	multicallSlipstream := options.allowKnownSlipstreamModules && a.Chain.SlipstreamStateProof && len(initialized) > v3MulticallTickLimit
	if v.TickReadMulticall || multicallSlipstream {
		address, digest := v3MulticallDeployment(a.Chain.Key)
		if address == "" || (!multicallSlipstream && !config.SupportsV3TickMulticall(a.Chain.Key, p.Protocol)) || batchSize != 0 || options.height == 0 {
			return domain.Pool{}, errors.New("V3_TICK_MULTICALL_CONFIG")
		}
		if len(initialized) != 0 {
			if _, e = a.verifyCode(ctx, address, digest, anchor); e != nil {
				return domain.Pool{}, fmt.Errorf("V3_TICK_MULTICALL_CODE: %w", e)
			}
		}
		multicall := v3MulticallReader{client: a.Client, address: address, pool: p.ID, anchor: anchor, height: options.height}
		read, batchSize = multicall.readTicks, v3MulticallTickLimit
	}
	pancakeSwapState := a.Chain.PancakeV3SwapState && p.Protocol == "pancake-v3" && options.expectedPancakeLm == ""
	var feeTicks []domain.V3TickFeeGrowth
	if pancakeSwapState || (a.Chain.UniswapV3SwapFees && p.Protocol == "uniswap-v3") {
		state.SwapFees, e = reader.readSwapFees(ctx, len(initialized))
		if e != nil {
			return domain.Pool{}, e
		}
		feeTicks = state.SwapFees.Ticks
	}
	var oracleTicks []domain.V3TickOracle
	if pancakeSwapState || (a.Chain.UniswapV3SwapOracle && p.Protocol == "uniswap-v3") {
		state.Oracle, e = reader.readSwapOracle(ctx, slot, options.bankUnixTimestamp, len(initialized))
		if e != nil {
			return domain.Pool{}, e
		}
		oracleTicks = state.Oracle.Ticks
	}
	state.Ticks, e = readV3Ticks(ctx, initialized, v.TickReadConcurrency, batchSize, p.Protocol == "aerodrome-slipstream", feeTicks, oracleTicks, read)
	if e != nil {
		return domain.Pool{}, e
	}
	return pool, pool.Validate()
}

type v3PoolReader struct {
	client          *rpc.Client
	address, origin string
	anchor          map[string]any
}

func (r v3PoolReader) readSwapFees(ctx context.Context, tickCount int) (*domain.V3SwapFeeState, error) {
	fees := &domain.V3SwapFeeState{Ticks: make([]domain.V3TickFeeGrowth, tickCount)}
	for _, item := range []struct {
		signature string
		value     *domain.Amount
	}{
		{"feeGrowthGlobal0X128()", &fees.FeeGrowthGlobal0X128},
		{"feeGrowthGlobal1X128()", &fees.FeeGrowthGlobal1X128},
	} {
		raw, err := r.call(ctx, singletonSelector(item.signature), 1)
		if err != nil {
			return nil, err
		}
		*item.value = domain.Amount(new(big.Int).SetBytes(raw).String())
	}
	_, err := r.callValidated(ctx, singletonSelector("protocolFees()"), 2, func(raw []byte) error {
		fee0, err := wordUint(raw[:32], 128)
		if err != nil {
			return err
		}
		fee1, err := wordUint(raw[32:], 128)
		if err != nil {
			return err
		}
		fees.ProtocolFees0, fees.ProtocolFees1 = domain.Amount(fee0.String()), domain.Amount(fee1.String())
		return nil
	})
	if err != nil {
		return nil, err
	}
	return fees, nil
}

func (r v3PoolReader) params(data string) []any {
	request := map[string]any{"to": r.address, "data": data}
	if r.origin != "" {
		request["from"] = r.origin
	}
	return []any{request, r.anchor}
}
func v3ABIWords(result string, words int) ([]byte, error) {
	raw, err := hex.DecodeString(strings.TrimPrefix(result, "0x"))
	if err != nil || len(raw) != words*32 {
		return nil, errors.New("V3_ABI_SIZE")
	}
	return raw, nil
}
func (r v3PoolReader) call(ctx context.Context, data string, words int) ([]byte, error) {
	return r.callValidated(ctx, data, words, nil)
}

func (r v3PoolReader) callValidated(ctx context.Context, data string, words int, validate func([]byte) error) ([]byte, error) {
	var result string
	var value []byte
	_, err := rpc.CallValidated(ctx, r.client, "eth_call", r.params(data), &result, func(candidate *string) error {
		var decodeErr error
		value, decodeErr = v3ABIWords(*candidate, words)
		if decodeErr == nil && validate != nil {
			return validate(value)
		}
		return decodeErr
	})
	if err != nil {
		return nil, err
	}
	return value, nil
}

func (r v3PoolReader) readTicks(ctx context.Context, indices []int32, words int) ([][]byte, error) {
	const selector = "0xf30dba93"
	if len(indices) == 1 {
		value, err := r.callValidated(ctx, selector+signedArg(indices[0]), words, checkV3TickLiquidity)
		if err != nil {
			return nil, err
		}
		return [][]byte{value}, nil
	}
	params := make([][]any, len(indices))
	for i, tick := range indices {
		params[i] = r.params(selector + signedArg(tick))
	}
	var values [][]byte
	_, err := r.client.BatchEthCallValidated(ctx, params, func(results *[]string) error {
		decoded := make([][]byte, len(*results))
		for i, result := range *results {
			value, err := v3ABIWords(result, words)
			if err != nil {
				return err
			}
			if err = checkV3TickLiquidity(value); err != nil {
				return err
			}
			decoded[i] = value
		}
		values = decoded
		return nil
	})
	if err != nil {
		return nil, err
	}
	return values, nil
}

// Each batch uses the same block hash and caller for all of its getters.
// Install in bitmap order only after every bounded group has completed.
func readV3Ticks(ctx context.Context, indices []int32, concurrency, batchSize uint32, slipstream bool, feeTicks []domain.V3TickFeeGrowth, oracleTicks []domain.V3TickOracle, read func(context.Context, []int32, int) ([][]byte, error)) ([]domain.V3Tick, error) {
	words := 8
	if slipstream {
		words = 10
	}
	ticks := make([]domain.V3Tick, len(indices))
	group, requests := errgroup.WithContext(ctx)
	group.SetLimit(max(1, int(concurrency)))
	size := max(1, int(batchSize))
	for first := 0; first < len(indices); first += size {
		if requests.Err() != nil {
			break
		}
		batch := indices[first:min(first+size, len(indices))]
		group.Go(func() error {
			values, err := read(requests, batch, words)
			if err != nil {
				return err
			}
			for i, index := range batch {
				var oracle *domain.V3TickOracle
				if oracleTicks != nil {
					oracle = &oracleTicks[first+i]
				}
				tick, err := decodeV3Tick(index, values[i], slipstream, oracle)
				if err != nil {
					return err
				}
				ticks[first+i] = tick
				if feeTicks != nil {
					feeTicks[first+i] = domain.V3TickFeeGrowth{
						Tick:                  index,
						FeeGrowthOutside0X128: domain.Amount(new(big.Int).SetBytes(values[i][64:96]).String()),
						FeeGrowthOutside1X128: domain.Amount(new(big.Int).SetBytes(values[i][96:128]).String()),
					}
				}
			}
			return nil
		})
	}
	if err := group.Wait(); err != nil {
		return nil, err
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	return ticks, nil
}

func v3TickLiquidity(b []byte) (*big.Int, *big.Int, error) {
	if len(b) < 64 {
		return nil, nil, errors.New("V3_ABI_SIZE")
	}
	gross, e := wordUint(b[:32], 128)
	if e != nil {
		return nil, nil, e
	}
	net, e := wordInt(b[32:64], 128)
	if e != nil {
		return nil, nil, e
	}
	if gross.Sign() == 0 || new(big.Int).Abs(net).Cmp(gross) > 0 {
		return nil, nil, errors.New("V3_INCOMPLETE_TICKS")
	}
	return gross, net, nil
}

func checkV3TickLiquidity(b []byte) error {
	_, _, err := v3TickLiquidity(b)
	return err
}

func decodeV3Tick(index int32, b []byte, slipstream bool, oracle *domain.V3TickOracle) (domain.V3Tick, error) {
	offset := 0
	if slipstream {
		offset = 64
	}
	if len(b) != 256+offset {
		return domain.V3Tick{}, errors.New("V3_ABI_SIZE")
	}
	gross, net, e := v3TickLiquidity(b)
	if e != nil {
		return domain.V3Tick{}, e
	}
	if slipstream {
		if _, e = wordInt(b[64:96], 128); e != nil {
			return domain.V3Tick{}, e
		}
	}
	tickCumulative, e := wordInt(b[128+offset:160+offset], 56)
	if e != nil {
		return domain.V3Tick{}, e
	}
	secondsPerLiquidity, e := wordUint(b[160+offset:192+offset], 160)
	if e != nil {
		return domain.V3Tick{}, e
	}
	seconds, e := wordUint(b[192+offset:224+offset], 32)
	if e != nil {
		return domain.V3Tick{}, e
	}
	flag, e := wordUint(b[224+offset:256+offset], 1)
	if e != nil || flag.Uint64() != 1 {
		return domain.V3Tick{}, errors.New("V3_INCOMPLETE_TICKS")
	}
	if oracle != nil {
		*oracle = domain.V3TickOracle{
			Tick:                           index,
			TickCumulativeOutside:          tickCumulative.String(),
			SecondsPerLiquidityOutsideX128: domain.Amount(secondsPerLiquidity.String()),
			SecondsOutside:                 uint32(seconds.Uint64()),
		}
	}
	return domain.V3Tick{Tick: index, LiquidityGross: domain.Amount(gross.String()), LiquidityNet: net.String()}, nil
}
