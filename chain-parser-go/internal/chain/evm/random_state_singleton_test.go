package evm

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"maps"
	"math/big"
	"math/rand"
	"net/http"
	"reflect"
	"slices"
	"strings"
	"testing"
	"time"

	"golang.org/x/crypto/sha3"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

const (
	rssChain     = "evm:31337"
	rssBlockHash = "0xa379d3b9713e200c7265b98f531c39fb85a4caf18f46c922ef3482bc6ee0e725"
)

func rssAnchor() map[string]any {
	return map[string]any{"blockHash": rssBlockHash, "requireCanonical": true}
}

// The two generators share only test-side ABI primitives and the transport.
// Words and storage keys are hex without 0x until they enter the RPC envelope.
func rssSHA(runtime []byte) string {
	sum := sha256.Sum256(runtime)
	return hex.EncodeToString(sum[:])
}

func rssKeccak(b []byte) string {
	h := sha3.NewLegacyKeccak256()
	h.Write(b)
	return hex.EncodeToString(h.Sum(nil))
}

func rssSelector(signature string) string { return "0x" + rssKeccak([]byte(signature))[:8] }

func rssHash(words string) string {
	b, err := hex.DecodeString(words)
	if err != nil {
		panic(err)
	}
	return rssKeccak(b)
}

func rssWord(n *big.Int) string {
	v := new(big.Int).Mod(n, new(big.Int).Lsh(big.NewInt(1), 256))
	return fmt.Sprintf("%064x", v)
}

func rssInt(n int64) string      { return rssWord(big.NewInt(n)) }
func rssAddr(addr string) string { return strings.Repeat("0", 24) + addr[2:] }

func rssOffset(slot string, n int64) string {
	base, ok := new(big.Int).SetString(slot, 16)
	if !ok {
		panic(slot)
	}
	return rssWord(base.Add(base, big.NewInt(n)))
}

type rssKey struct{ method, to, data string }

// A fresh set of single-use responses per read. Early rejection may leave
// requests unconsumed, but even the failing request must use the fixed block.
type rssRPC struct {
	t       *testing.T
	results map[rssKey]string
}

func rssNewRPC(t *testing.T) *rssRPC {
	return &rssRPC{t: t, results: make(map[rssKey]string)}
}

func (r *rssRPC) code(to string, runtime []byte) rssKey {
	k := rssKey{"eth_getCode", to, ""}
	r.results[k] = "0x" + hex.EncodeToString(runtime)
	return k
}

func (r *rssRPC) call(to, signature, args, result string) rssKey {
	k := rssKey{"eth_call", to, rssSelector(signature) + args}
	r.results[k] = "0x" + result
	return k
}

func (r *rssRPC) adapter() *Adapter {
	c := rpc.New([]string{"https://random-state.invalid"}, 5*time.Second, 2<<20)
	c.HTTP.Transport = r
	return &Adapter{Client: c, Chain: config.Chain{Key: rssChain}}
}

func (r *rssRPC) RoundTrip(req *http.Request) (*http.Response, error) {
	defer req.Body.Close()
	var q struct {
		JSONRPC string
		ID      int
		Method  string
		Params  []any
	}
	if err := json.NewDecoder(req.Body).Decode(&q); err != nil {
		r.t.Error(err)
		return nil, err
	}
	if req.Method != http.MethodPost || q.JSONRPC != "2.0" || q.ID != 1 || len(q.Params) != 2 || !reflect.DeepEqual(q.Params[1], rssAnchor()) {
		err := fmt.Errorf("unexpected or unanchored RPC: %+v", q)
		r.t.Error(err)
		return nil, err
	}
	key := rssKey{method: q.Method}
	switch q.Method {
	case "eth_getCode":
		key.to, _ = q.Params[0].(string)
	case "eth_call":
		call, _ := q.Params[0].(map[string]any)
		if len(call) == 2 {
			key.to, _ = call["to"].(string)
			key.data, _ = call["data"].(string)
		}
	}
	out, ok := r.results[key]
	if !ok {
		err := fmt.Errorf("unexpected or repeated RPC: %+v", q)
		r.t.Error(err)
		return nil, err
	}
	delete(r.results, key)
	body, err := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": q.ID, "result": out})
	if err != nil {
		return nil, err
	}
	return &http.Response{StatusCode: http.StatusOK, Body: io.NopCloser(bytes.NewReader(body))}, nil
}

func (r *rssRPC) checkConsumed() {
	r.t.Helper()
	for k := range r.results {
		r.t.Errorf("missing RPC: %+v", k)
	}
}

func rssCheckPool(t *testing.T, got, want domain.Pool) {
	t.Helper()
	if !reflect.DeepEqual(got, want) {
		g, _ := json.Marshal(got)
		w, _ := json.Marshal(want)
		t.Fatalf("pool mismatch\ngot  %s\nwant %s", g, w)
	}
}

func rssCheckError(t *testing.T, err error, want string) {
	t.Helper()
	cause := err
	for errors.Unwrap(cause) != nil {
		cause = errors.Unwrap(cause)
	}
	if cause == nil || cause.Error() != want {
		t.Fatalf("got %v, want %s", err, want)
	}
}

// Pick a price strictly inside the tick from the definition 2^96 * sqrt(1.0001^tick).
// Binary exponentiation at 256 bits keeps low price bits varied even near uint160.
func rssPrice(rng *rand.Rand, tick int32) *big.Int {
	f := func(n int64) *big.Float { return new(big.Float).SetPrec(256).SetInt64(n) }
	step := f(10001)
	step.Quo(step, f(10000))
	if tick < 0 {
		step.Quo(f(1), step)
		tick = -tick
	}
	ratio := f(1)
	for ; tick > 0; tick >>= 1 {
		if tick&1 != 0 {
			ratio.Mul(ratio, step)
		}
		step.Mul(step, step)
	}
	// A relative increment of 1..49 ppm is below sqrt(1.0001)-1.
	factor := f(1_000_001 + rng.Int63n(49))
	factor.Quo(factor, f(1_000_000))
	price := ratio.Sqrt(ratio)
	price.Mul(price, factor)
	n, _ := price.SetMantExp(price, 96).Int(nil)
	return n
}

type rssCLCase struct {
	node                                  *rssRPC
	cfg                                   config.PoolConfig
	want                                  domain.Pool
	code, key, slot, liquidity, firstTick rssKey
}

func rssCLTick(isV4 bool, gross, net *big.Int) string {
	if isV4 {
		return rssWord(net)[32:] + rssWord(gross)[32:]
	}
	return rssWord(gross) + rssWord(net) + rssInt(0) + rssInt(0)
}

func rssMakeCL(t *testing.T, protocol string, sample int) rssCLCase {
	rng := rand.New(rand.NewSource(0x71c40000 + int64(sample)))
	c := rssCLCase{node: rssNewRPC(t)}
	isV4 := protocol == "uniswap-v4"
	address := func(prefix byte) string { return fmt.Sprintf("0x%02x%022x%016x", prefix, rng.Uint64(), rng.Uint64()) }
	manager, token0, token1 := address(0xcc), address(0x11), address(0x22)
	hooks := "0x" + strings.Repeat("0", 40) // readSingletonCL is the static, hookless path.
	runtime := []byte{0x60, byte(rng.Intn(256)), 0x60, byte(rng.Intn(256)), 0x55}
	c.code = c.node.code(manager, runtime)
	spacing := 1 + rng.Int31n(1000)
	center := rng.Int31n(4) - 2
	// Exercise near-full-width prices and large signed mapping keys, while
	// keeping the three-word window strictly inside both usable boundaries.
	if sample%10 < 2 {
		spacing = 1
		center = 3430 + rng.Int31n(30)
		if sample%10 == 1 {
			center = -center
		}
	}
	tick := center*256*spacing + rng.Int31n(256*spacing)
	price := rssPrice(rng, tick)
	liquidity := new(big.Int).SetUint64(rng.Uint64())
	liquidity.Lsh(liquidity, 63).Add(liquidity, new(big.Int).Lsh(big.NewInt(1), 126))
	liquidity.Add(liquidity, big.NewInt(rng.Int63()))
	lp := uint32(rng.Int31n(1_000_000))
	feeLimit := 4000
	version := "pancake-infinity-cl/cl-1"
	if isV4 {
		feeLimit = 1000
		version = "uniswap-v4/core-1"
	}
	fee0, fee1 := uint32(rng.Intn(feeLimit+1)), uint32(rng.Intn(feeLimit+1))
	protocolFees := fee1*4096 + fee0

	key := rssAddr(token0) + rssAddr(token1)
	params := ""
	if isV4 {
		key += rssInt(int64(lp)) + rssInt(int64(spacing)) + rssAddr(hooks)
	} else {
		params = "0x" + rssInt(int64(spacing)*65536)
		key += rssAddr(hooks) + rssAddr(manager) + rssInt(int64(lp)) + params[2:]
	}
	id := rssHash(key)
	steps := uint32(1 + rng.Intn(8192))
	c.cfg = config.PoolConfig{
		ID: manager + "/0x" + id, Protocol: protocol, Token0: token0, Token1: token1,
		FeeNumerator: uint64(lp), FeeDenominator: 1_000_000,
		SingletonCL: &config.SingletonCLPoolConfig{
			Manager: manager, ExpectedManagerCodeSHA256: rssSHA(runtime), PoolID: "0x" + id,
			LPFee: lp, TickSpacing: spacing, Parameters: params, TickWordRadius: 1, MaxInitializedTicks: 8, MaxSteps: steps,
		},
	}
	core := domain.ConcentratedState{
		SqrtPriceX96: domain.Amount(price.String()), Tick: tick, Liquidity: domain.Amount(liquidity.String()),
		TickSpacing: spacing, MaxSteps: steps,
	}
	base := rssHash(id + rssInt(6))
	ext := func(slot, value string) rssKey { return c.node.call(manager, "extsload(bytes32)", slot, value) }
	if isV4 {
		packed := fmt.Sprintf("000000%06x%06x%06x%040x", lp, protocolFees, uint32(tick)&0xffffff, price)
		c.slot = ext(base, packed)
		c.liquidity = ext(rssOffset(base, 3), rssWord(liquidity))
	} else {
		c.node.call(manager, "paused()", "", rssInt(0))
		c.key = c.node.call(manager, "poolIdToPoolKey(bytes32)", id, key)
		c.slot = c.node.call(manager, "getSlot0(bytes32)", id,
			rssWord(price)+rssInt(int64(tick))+rssInt(int64(protocolFees))+rssInt(int64(lp)))
		c.liquidity = c.node.call(manager, "getLiquidity(bytes32)", id, rssWord(liquidity))
	}

	// Select unique tick offsets before constructing any bitmap. Include both
	// endpoints of one word regularly, including negative word positions.
	n := 2 + rng.Intn(7)
	offsets := make([]int, 0, n)
	if sample%4 == 0 {
		offsets = append(offsets, 0, 255)
	}
	for len(offsets) < n {
		if bit := rng.Intn(3 * 256); !slices.Contains(offsets, bit) {
			offsets = append(offsets, bit)
		}
	}
	slices.Sort(offsets)
	var words [3]big.Int
	for i, offset := range offsets {
		index := ((center-1)*256 + int32(offset)) * spacing
		word := &words[offset/256]
		word.SetBit(word, offset%256, 1)
		// Even at spacing 1 the gross cap exceeds 2^107. Keep the whole
		// window within uint128, with both signs represented in every case.
		net := new(big.Int).SetUint64(rng.Uint64())
		net.Lsh(net, uint(rng.Intn(42))).Add(net, big.NewInt(1))
		gross := new(big.Int).Add(net, big.NewInt(2*rng.Int63n(1<<60)))
		// The largest admissible signed magnitudes are the per-tick
		// gross cap, far below the two int128 wire endpoints.
		if sample%5 == 0 && (i == 0 || i == n-1) {
			count := 1 + 887272/spacing + (887272+spacing-1)/spacing
			max128 := new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 128), big.NewInt(1))
			gross.Quo(max128, big.NewInt(int64(count)))
			net.Set(gross)
		}
		if i == n-1 || i > 0 && rng.Intn(2) == 0 {
			net.Neg(net)
		}
		core.Ticks = append(core.Ticks, domain.V3Tick{Tick: index, LiquidityGross: domain.Amount(gross.String()), LiquidityNet: net.String()})
		arg := rssInt(int64(index))
		value := rssCLTick(isV4, gross, net)
		var k rssKey
		if isV4 {
			k = ext(rssHash(arg+rssOffset(base, 4)), value)
		} else {
			k = c.node.call(manager, "getPoolTickInfo(bytes32,int24)", id+arg, value)
		}
		if i == 0 {
			c.firstTick = k
		}
	}
	for i := range words {
		pos := center - 1 + int32(i)
		core.TickWords = append(core.TickWords, domain.V3BitmapWord{WordPos: pos, Bitmap: domain.Amount(words[i].String())})
		arg, value := rssInt(int64(pos)), rssWord(&words[i])
		if isV4 {
			ext(rssHash(arg+rssOffset(base, 5)), value)
		} else {
			c.node.call(manager, "getPoolBitmapInfo(bytes32,int16)", id+arg, value)
		}
	}
	c.want = domain.Pool{
		ChainKey: rssChain, PoolID: manager + "/0x" + id, Protocol: protocol, Token0: token0, Token1: token1,
		Reserve0: "0", Reserve1: "0", FeeNumerator: uint64(lp), FeeDenominator: 1_000_000,
		AdapterVersion: version, TokenBehavior: "standard",
		SingletonCL: &domain.SingletonCLState{
			Manager: manager, ManagerCodeSHA256: rssSHA(runtime), PoolID: "0x" + id,
			Hooks: hooks, Parameters: params, LPFee: lp, ProtocolFee0: fee0, ProtocolFee1: fee1, Core: core,
		},
	}
	return c
}

func TestRandomStateSingletonCL(t *testing.T) {
	for _, protocol := range []string{"uniswap-v4", "pancake-infinity-cl"} {
		t.Run(protocol, func(t *testing.T) {
			for i := range 200 {
				t.Run(fmt.Sprintf("sample-%03d", i), func(t *testing.T) {
					c := rssMakeCL(t, protocol, i)
					got, err := c.node.adapter().readSingletonCL(context.Background(), c.cfg, rssAnchor())
					if err != nil {
						t.Fatal(err)
					}
					c.node.checkConsumed()
					rssCheckPool(t, got, c.want)
				})
			}
		})
	}
}

func TestRandomStateSingletonCLInvalid(t *testing.T) {
	for _, protocol := range []string{"uniswap-v4", "pancake-infinity-cl"} {
		t.Run(protocol, func(t *testing.T) {
			isV4 := protocol == "uniswap-v4"
			// Both int128 endpoints fit the signed wire field. Neither can
			// fit a valid gross amount (capped by the usable tick count).
			limit := new(big.Int).Lsh(big.NewInt(1), 127)
			negative := new(big.Int).Neg(limit)
			positive := new(big.Int).Sub(limit, big.NewInt(1))
			zero, one := big.NewInt(0), big.NewInt(1)
			for i := range 8 {
				t.Run(fmt.Sprintf("sample-%d", i), func(t *testing.T) {
					// Each corrupt reply is served in isolation. Require that
					// the reader actually requested it before rejecting the state.
					sample := 200 + i
					base := rssMakeCL(t, protocol, sample)
					slot := base.node.results[base.slot]
					check := func(name string, k rssKey, result, want string) {
						t.Run(name, func(t *testing.T) {
							node := &rssRPC{t: t, results: maps.Clone(base.node.results)}
							node.results[k] = result
							_, err := node.adapter().readSingletonCL(context.Background(), base.cfg, rssAnchor())
							if _, unused := node.results[k]; unused {
								t.Fatal("corrupt response never requested")
							}
							rssCheckError(t, err, want)
						})
					}
					check("short", base.slot, slot[:len(slot)-2], "SINGLETON_ABI_SIZE")
					check("long", base.slot, slot+rssInt(0), "SINGLETON_ABI_SIZE")
					check("prefix", base.slot, slot[2:], "SINGLETON_ABI_ENCODING")
					check("hash", base.code, "0x6000", "SINGLETON_CODE_HASH_MISMATCH")
					check("liquidity", base.liquidity, "0x"+rssInt(-1), "SINGLETON_LIQUIDITY_WIDTH")
					check("bitmap-empty-tick", base.firstTick, "0x"+rssCLTick(isV4, zero, zero), "SINGLETON_TICK_GROSS")
					check("min-net", base.firstTick, "0x"+rssCLTick(isV4, one, negative), "SINGLETON_TICK_NET")
					check("max-net", base.firstTick, "0x"+rssCLTick(isV4, one, positive), "SINGLETON_TICK_NET")
					if isV4 {
						check("reserved", base.slot, "0x1"+slot[3:], "SINGLETON_SLOT0_RESERVED")
						check("protocol-fee", base.slot, slot[:14]+"ffffff"+slot[20:], "SINGLETON_PROTOCOL_FEE_RANGE")
						check("lp-fee", base.slot, slot[:8]+"ffffff"+slot[14:], "SINGLETON_LP_FEE_MISMATCH")
					} else {
						key := base.node.results[base.key]
						check("hooks", base.key, key[:2+2*64]+rssInt(1)+key[2+3*64:], "SINGLETON_RETURNED_KEY_IDENTITY")
						check("parameters", base.key, key[:2+5*64]+rssInt(int64(base.cfg.SingletonCL.TickSpacing)*65536+1), "SINGLETON_RETURNED_KEY_PARAMETERS")
						check("price", base.slot, "0x1"+slot[3:], "SINGLETON_PRICE_WIDTH")
						check("protocol-fee", base.slot, slot[:2+2*64]+rssInt(0xffffff)+slot[2+3*64:], "SINGLETON_PROTOCOL_FEE_RANGE")
						check("lp-fee", base.slot, slot[:2+3*64]+rssInt(0xffffff), "SINGLETON_LP_FEE_MISMATCH")
						// -1 encoded without sign extension in the int24 and int128 words.
						check("tick-sign", base.slot, slot[:2+64]+rssInt(0xffffff)+slot[2+2*64:], "SINGLETON_TICK_WIDTH")
						check("net-sign", base.firstTick, "0x"+rssInt(1)+strings.Repeat("0", 32)+strings.Repeat("f", 32)+rssInt(0)+rssInt(0), "SINGLETON_TICK_NET_WIDTH")
					}
				})
			}
			t.Run("nonzero-hook-parameters", func(t *testing.T) {
				c := rssMakeCL(t, protocol, 209)
				c.cfg.SingletonCL.Parameters = "0x" + rssInt(int64(c.cfg.SingletonCL.TickSpacing)*65536+1)
				_, err := c.node.adapter().readSingletonCL(context.Background(), c.cfg, rssAnchor())
				rssCheckError(t, err, "SINGLETON_PARAMETERS")
			})
			t.Run("block", func(t *testing.T) {
				c := rssMakeCL(t, protocol, 208)
				anchor := rssAnchor()
				anchor["requireCanonical"] = false
				_, err := c.node.adapter().readSingletonCL(context.Background(), c.cfg, anchor)
				rssCheckError(t, err, "SINGLETON_BLOCK_HASH_REQUIRED")
			})
		})
	}
}
