package evm

import (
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

var (
	v3InitializeTopic = crypto.Keccak256Hash([]byte("Initialize(uint160,int24)")).Hex()
	v3MintTopic       = crypto.Keccak256Hash([]byte("Mint(address,address,int24,int24,uint128,uint256,uint256)")).Hex()
	v3BurnTopic       = crypto.Keccak256Hash([]byte("Burn(address,int24,int24,uint128,uint256,uint256)")).Hex()
)

// Initialize and Swap set price and tick. A later liquidity change can affect
// active liquidity without changing either of these fields.
func verifyV3PriceEvents(ctx context.Context, logs iter.Seq2[uint64, Log], pools []domain.Pool) error {
	type priceState struct {
		core  *domain.V3State
		topic string
	}
	scope := make(map[string]priceState)
	for _, pool := range pools {
		state := priceState{core: pool.V3, topic: v3SwapTopic}
		switch {
		case pool.PancakeBscLm != nil:
			state = priceState{core: pool.PancakeBscLm.Ledger.Core, topic: pancakeV3SwapTopic}
		case pool.PancakeLm != nil:
			state = priceState{core: pool.PancakeLm.Core, topic: pancakeV3SwapTopic}
		case pool.SlipstreamContext != nil:
			state.core = pool.SlipstreamContext.Core
		case pool.Protocol == "pancake-v3":
			state.topic = pancakeV3SwapTopic
		}
		if state.core != nil {
			scope[pool.PoolID] = state
		}
	}
	if len(scope) == 0 {
		return nil
	}
	type anchoredLog struct {
		index uint64
		log   Log
	}
	last := make(map[string]anchoredLog)
	for index, log := range logs {
		if err := ctx.Err(); err != nil {
			return err
		}
		id := strings.ToLower(log.Address)
		if state, ok := scope[id]; ok && len(log.Topics) > 0 &&
			(strings.EqualFold(log.Topics[0], state.topic) || strings.EqualFold(log.Topics[0], v3InitializeTopic)) {
			last[id] = anchoredLog{index, log}
		}
	}
	type liquidityReplay struct {
		index uint64
		value *big.Int
	}
	replays := make(map[string]liquidityReplay)
	for id, anchor := range last {
		log := anchor.log
		state := scope[id]
		size := 160
		topics, priceOffset, tickOffset := 3, 64, 128
		if state.topic == pancakeV3SwapTopic {
			size = 224
		}
		if strings.EqualFold(log.Topics[0], v3InitializeTopic) {
			size, topics, priceOffset, tickOffset = 64, 1, 0, 32
		}
		if len(log.Topics) != topics || !singletonHex(log.Data, size) {
			return errors.New("V3_PRICE_EVENT_ABI")
		}
		raw, err := hex.DecodeString(log.Data[2:])
		if err != nil {
			return err
		}
		price, err := wordUint(raw[priceOffset:priceOffset+32], 160)
		if err != nil {
			return err
		}
		tick, err := wordInt(raw[tickOffset:tickOffset+32], 24)
		if err != nil {
			return err
		}
		if domain.Amount(price.String()) != state.core.SqrtPriceX96 || int32(tick.Int64()) != state.core.Tick {
			return errors.New("V3_PRICE_EVENT_MISMATCH")
		}
		liquidity := new(big.Int)
		if size != 64 {
			liquidity, err = wordUint(raw[96:128], 128)
			if err != nil {
				return err
			}
		}
		replays[id] = liquidityReplay{index: anchor.index, value: liquidity}
	}
	for index, log := range logs {
		if err := ctx.Err(); err != nil {
			return err
		}
		id := strings.ToLower(log.Address)
		state, ok := scope[id]
		if !ok || len(log.Topics) == 0 {
			continue
		}
		topic := strings.ToLower(log.Topics[0])
		if topic != v3MintTopic && topic != v3BurnTopic {
			continue
		}
		mint := topic == v3MintTopic
		bounds, _, amount, err := decodeV3LiquidityWords(log, mint)
		if err != nil {
			return err
		}
		spacing := state.core.TickSpacing
		if spacing <= 0 || bounds[0]%spacing != 0 || bounds[1]%spacing != 0 {
			return errors.New("V3_LIQUIDITY_EVENT_TICK_SPACING")
		}
		if replay, ok := replays[id]; ok && index > replay.index {
			if err := applyV3LiquidityEvent(bounds, amount, mint, state.core.Tick, replay.value); err != nil {
				return err
			}
		}
	}
	for id, replay := range replays {
		if domain.Amount(replay.value.String()) != scope[id].core.Liquidity {
			return errors.New("V3_ACTIVE_LIQUIDITY_MISMATCH")
		}
	}
	return nil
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
	state.Ticks, e = readV3Ticks(ctx, initialized, v.TickReadConcurrency, batchSize, p.Protocol == "aerodrome-slipstream", read)
	if e != nil {
		return domain.Pool{}, e
	}
	pool := domain.Pool{ChainKey: a.Chain.Key, PoolID: p.ID, Protocol: p.Protocol, Token0: p.Token0, Token1: p.Token1, Reserve0: "0", Reserve1: "0", FeeNumerator: fee.Uint64(), FeeDenominator: 1000000, AdapterVersion: profile.AdapterVersion, TokenBehavior: "standard", V3: state}
	return pool, pool.Validate()
}

type v3PoolReader struct {
	client          *rpc.Client
	address, origin string
	anchor          map[string]any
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
func readV3Ticks(ctx context.Context, indices []int32, concurrency, batchSize uint32, slipstream bool, read func(context.Context, []int32, int) ([][]byte, error)) ([]domain.V3Tick, error) {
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
				tick, err := decodeV3Tick(index, values[i], slipstream)
				if err != nil {
					return err
				}
				ticks[first+i] = tick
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

func decodeV3Tick(index int32, b []byte, slipstream bool) (domain.V3Tick, error) {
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
	if _, e = wordInt(b[128+offset:160+offset], 56); e != nil {
		return domain.V3Tick{}, e
	}
	if _, e = wordUint(b[160+offset:192+offset], 160); e != nil {
		return domain.V3Tick{}, e
	}
	if _, e = wordUint(b[192+offset:224+offset], 32); e != nil {
		return domain.V3Tick{}, e
	}
	flag, e := wordUint(b[224+offset:256+offset], 1)
	if e != nil || flag.Uint64() != 1 {
		return domain.V3Tick{}, errors.New("V3_INCOMPLETE_TICKS")
	}
	return domain.V3Tick{Tick: index, LiquidityGross: domain.Amount(gross.String()), LiquidityNet: net.String()}, nil
}
