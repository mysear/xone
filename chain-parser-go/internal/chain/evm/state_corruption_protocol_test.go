package evm

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"math/big"
	"math/rand"
	"net/http"
	"os"
	"reflect"
	"strings"
	"testing"
	"time"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

// Compact fixtures can expose fewer than 400 distinct mutations in one pass.
// Rebuilding the transport for each pass keeps every mutation independent.
func runStateReaderAtLeast(t *testing.T, makeReader func() stateReader, limit, minimum int) {
	t.Helper()
	total := 0
	for total < minimum {
		r := runStateReader(t, makeReader(), limit)
		total += r.corrupted
	}
	t.Logf("reader-total minimum=%d corrupted=%d", minimum, total)
}

func assertStateReaderBaseline(t *testing.T, s stateReader, want any) {
	t.Helper()
	client := rpc.New([]string{"memory://state-baseline"}, 5*time.Second, 1<<22)
	client.HTTP.Transport = s.transport()
	got, err := s.read(context.Background(), client)
	if err != nil {
		t.Fatalf("%s baseline read: %v", s.name, err)
	}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("%s baseline fields mismatch\ngot=%#v\nwant=%#v", s.name, got, want)
	}
}

type stateReaderRSSRPC struct{ base *rssRPC }

// stateReaderMemRPC is a port-free JSON-RPC transport for fixtures whose
// existing tests use httptest. It decodes the request and delegates only the
// requested selector/slot to the fixture callback.
type stateReaderMemRPC struct {
	fn func(method, to, data string) (string, error)
}

func (r stateReaderMemRPC) RoundTrip(req *http.Request) (*http.Response, error) {
	body, err := io.ReadAll(req.Body)
	if err != nil {
		return nil, err
	}
	_ = req.Body.Close()
	var q struct {
		Method string            `json:"method"`
		Params []json.RawMessage `json:"params"`
	}
	if err := json.Unmarshal(body, &q); err != nil {
		return nil, err
	}
	var to, data string
	if len(q.Params) > 0 && q.Method == "eth_getCode" {
		_ = json.Unmarshal(q.Params[0], &to)
	}
	if len(q.Params) > 0 && q.Method == "eth_getStorageAt" {
		_ = json.Unmarshal(q.Params[0], &to)
		_ = json.Unmarshal(q.Params[1], &data)
	}
	if len(q.Params) > 0 && q.Method == "eth_call" {
		var call map[string]string
		_ = json.Unmarshal(q.Params[0], &call)
		to, data = call["to"], call["data"]
	}
	value, err := r.fn(q.Method, to, data)
	if err != nil {
		return nil, err
	}
	out, err := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": 1, "result": value})
	if err != nil {
		return nil, err
	}
	return &http.Response{StatusCode: http.StatusOK, Body: io.NopCloser(bytes.NewReader(out)), ContentLength: int64(len(out))}, nil
}

func (r *stateReaderRSSRPC) RoundTrip(req *http.Request) (*http.Response, error) {
	body, err := io.ReadAll(req.Body)
	if err != nil {
		return nil, err
	}
	_ = req.Body.Close()
	var q struct {
		Method string            `json:"method"`
		Params []json.RawMessage `json:"params"`
	}
	_ = json.Unmarshal(body, &q)
	key := rssKey{method: q.Method}
	if len(q.Params) > 0 {
		if q.Method == "eth_getCode" {
			_ = json.Unmarshal(q.Params[0], &key.to)
		}
		if q.Method == "eth_getStorageAt" && len(q.Params) > 1 {
			_ = json.Unmarshal(q.Params[0], &key.to)
			_ = json.Unmarshal(q.Params[1], &key.data)
		}
		if q.Method == "eth_call" {
			var call map[string]string
			_ = json.Unmarshal(q.Params[0], &call)
			key.to, key.data = call["to"], call["data"]
		}
	}
	value, ok := r.base.results[key]
	if !ok {
		return nil, fmt.Errorf("state reader unexpected RPC %s %s", key.method, key.data)
	}
	encoded, err := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": 1, "result": value})
	if err != nil {
		return nil, err
	}
	return &http.Response{StatusCode: http.StatusOK, Body: io.NopCloser(bytes.NewReader(encoded)), ContentLength: int64(len(encoded))}, nil
}

// stateReader cases below all perform a complete production reader call against
// an existing in-memory transport. The corruption harness records the exact
// request key and mutates only the selected response, so retries cannot hide a
// mutation. Fields deliberately ignored are documented at the selector/word
// level in the case itself.

func stateReaderV2(t *testing.T) stateReader {
	anchor := map[string]any{"blockHash": rsvBlockHash, "requireCanonical": true}
	r0 := new(big.Int).Lsh(big.NewInt(3), 80)
	r1 := new(big.Int).Lsh(big.NewInt(5), 96)
	return stateReader{
		name:      "v2-base",
		transport: func() http.RoundTripper { return &rsvTransport{t: t, reserve: rsvReserveReply(r0, r1, ^uint32(0)-7)} },
		read: func(ctx context.Context, c *rpc.Client) (any, error) {
			a := Adapter{Client: c, Chain: config.Chain{Key: "evm:31337"}}
			pool, ts, err := a.readV2Base(ctx, rsvPoolConfig(), anchor)
			return struct {
				Pool      domain.Pool
				Timestamp uint32
			}{pool, ts}, err
		},
		ignored: func(r stateReply, c stateCorruption) string {
			if (strings.Contains(r.params, rsvSelector("token0()")) || strings.Contains(r.params, rsvSelector("token1()"))) && c.word == 0 {
				return "token identity word 0 is admission-only and checked against PoolConfig at v2.go:112-130"
			}
			// getReserves() word 2 is the pair timestamp. It is returned by
			// readV2Base for cache bookkeeping, while pool state excludes it.
			if strings.Contains(r.params, rsvSelector("getReserves()")) && c.word == 2 {
				return "getReserves() word 2 is only the returned reserve timestamp; readV2Base stores it outside Pool at v2.go:93-171"
			}
			return ""
		},
		verify: func(r stateReply, c stateCorruption, got any) error {
			v := got.(struct {
				Pool      domain.Pool
				Timestamp uint32
			})
			if strings.Contains(r.params, rsvSelector("getReserves()")) && len(c.data) >= 96 {
				want0 := new(big.Int).SetBytes(c.data[:32]).String()
				want1 := new(big.Int).SetBytes(c.data[32:64]).String()
				wantTs := new(big.Int).SetBytes(c.data[64:96]).Uint64()
				if v.Pool.Reserve0 != domain.Amount(want0) || v.Pool.Reserve1 != domain.Amount(want1) || v.Timestamp != uint32(wantTs) {
					return fmt.Errorf("V2 accepted mutation mismatch got=%#v want=%s/%s/%d", v, want0, want1, wantTs)
				}
			}
			return nil
		},
	}
}

func TestStateReaderV2(t *testing.T) {
	t.Parallel()
	runStateReaderAtLeast(t, func() stateReader { return stateReaderV2(t) }, 600, 400)
}

func stateReaderBalancerWeighted(t *testing.T) stateReader {
	m := rsvBalFixture(rand.New(rand.NewSource(0x5a17e2026)))
	block := domain.BlockRef{Number: ^uint64(0), Hash: m.anchor["blockHash"].(string), TimestampMS: 100000}
	return stateReader{
		name:      "balancer-weighted",
		transport: func() http.RoundTripper { return rsvBalRT{t: t, m: m} },
		read: func(ctx context.Context, c *rpc.Client) (any, error) {
			a := &Adapter{Client: c, Chain: config.Chain{Key: "evm:31337"}}
			return a.readMultiAsset(ctx, rsvBalConfig(m), m.anchor, block)
		},
		ignored: func(r stateReply, c stateCorruption) string {
			switch {
			case strings.Contains(r.params, rsvBalSelectorGetVault) || strings.Contains(r.params, rsvBalSelectorGetPoolID) || strings.Contains(r.params, rsvBalSelectorGetPool+" "):
				return "Balancer vault/pool-id/registration words are identity admission checks at multi_asset.go:15-90"
			case strings.Contains(r.params, "eth_getCode"):
				return "Balancer code bytes are admission hashes at multi_asset.go:30-60"
			case strings.Contains(r.params, rsvBalSelectorDecimals):
				return "Balancer decimals are used to derive scaling factors, and malformed width rejects at multi_asset.go:180-205"
			case strings.Contains(r.params, rsvBalSelectorPausedState) && c.word > 0:
				return "Balancer paused-state words 1-2 are pause timestamps, not retained pool state, at multi_asset.go:245-260"
			case strings.Contains(r.params, rsvBalSelectorTokenInfo) && c.word > 0:
				return "Balancer getPoolTokenInfo words 1-3 are managed balance/last-change/asset-manager metadata; only word 0 cash is retained at multi_asset.go:230-300"
			case strings.Contains(r.params, rsvBalSelectorPoolTokens) && c.word >= 2 && c.word < 8:
				return "Balancer pool-token response words 2-7 are last-change/count/token identity metadata; balances begin at word 8 at multi_asset.go:230-300"
			}
			return ""
		},
		verify: func(r stateReply, c stateCorruption, got any) error {
			p := got.(domain.Pool)
			if p.MultiAsset == nil || len(p.MultiAsset.Assets) != 3 || len(p.MultiAsset.Weights) != 3 {
				return fmt.Errorf("Balancer state incomplete %#v", p)
			}
			if strings.Contains(r.params, rsvBalSelectorPoolTokens) && len(c.data) >= 32*11 {
				// ABI dynamic response has balances at words 8,9,10.
				for i := 0; i < 3; i++ {
					if c.word == 8+i {
						want := new(big.Int).SetBytes(c.data[(8+i)*32 : (9+i)*32]).String()
						if p.MultiAsset.Assets[i].Balance != domain.Amount(want) {
							return fmt.Errorf("Balancer balance[%d] got=%s want=%s", i, p.MultiAsset.Assets[i].Balance, want)
						}
					}
				}
			}
			if strings.Contains(r.params, rsvBalSelectorWeights) && len(c.data) >= 32*5 {
				for i := 0; i < 3; i++ {
					if c.word == 2+i {
						want := new(big.Int).SetBytes(c.data[(2+i)*32 : (3+i)*32]).String()
						if p.MultiAsset.Weights[i] != domain.Amount(want) {
							return fmt.Errorf("Balancer weight[%d] got=%s want=%s", i, p.MultiAsset.Weights[i], want)
						}
					}
				}
			}
			return nil
		},
	}
}

func TestStateReaderBalancerWeighted(t *testing.T) {
	t.Parallel()
	runStateReaderAtLeast(t, func() stateReader { return stateReaderBalancerWeighted(t) }, 600, 400)
}

func stateReaderBalancerStable(t *testing.T) stateReader {
	m := rsvBalStableFixture(rand.New(rand.NewSource(0x5a17e2027)))
	m.balances[0], m.balances[1] = big.NewInt(1234567), big.NewInt(7654321)
	m.scales[0], m.scales[1] = new(big.Int).Exp(big.NewInt(10), big.NewInt(18), nil), new(big.Int).Exp(big.NewInt(10), big.NewInt(19), nil)
	m.amp, m.fee = big.NewInt(123456), big.NewInt(1234567890123)
	return stateReader{
		name:      "balancer-stable",
		transport: func() http.RoundTripper { return rsvBalStableRT{t: t, m: m} },
		read: func(ctx context.Context, c *rpc.Client) (any, error) {
			return (&Adapter{Client: c, Chain: config.Chain{Key: "evm:31337"}}).readStable(ctx, rsvBalStableConfig(m), m.anchor)
		},
		ignored: func(r stateReply, c stateCorruption) string {
			if strings.Contains(r.params, rsvBalSelectorAmplification) && (c.word == 1 || c.word == 2) {
				return fmt.Sprintf("stable amplification words %d are update/precision validation only at stable.go:255-275", c.word)
			}
			if strings.Contains(r.params, rsvBalSelectorPausedState) {
				return "stable paused-state words are admission checks only at stable.go:245-260"
			}
			if strings.Contains(r.params, rsvBalSelectorGetVault) || strings.Contains(r.params, rsvBalSelectorGetPoolID) || strings.Contains(r.params, rsvBalSelectorGetPool) || strings.Contains(r.params, "eth_getCode") {
				return "stable identity/code response is admission-only at stable.go:74-150"
			}
			if strings.Contains(r.params, rsvBalSelectorPoolTokens) && c.word >= 2 && c.word < 7 {
				return fmt.Sprintf("stable pool-token metadata word %d is count/address metadata and not retained at stable.go:285-300", c.word)
			}
			return ""
		},
		verify: func(r stateReply, c stateCorruption, got any) error {
			p := got.(domain.Pool)
			if p.Stable == nil {
				return fmt.Errorf("stable state missing")
			}
			if strings.Contains(r.params, rsvBalSelectorScaling) && c.word >= 2 && c.word <= 3 && len(c.data) >= 32*(c.word+1) {
				want := domain.Amount(new(big.Int).SetBytes(c.data[c.word*32 : (c.word+1)*32]).String())
				if (c.word == 2 && p.Stable.Rate0 != want) || (c.word == 3 && p.Stable.Rate1 != want) {
					return fmt.Errorf("stable rate mismatch word=%d", c.word)
				}
			}
			if strings.Contains(r.params, rsvBalSelectorPoolTokens) && c.word >= 7 && c.word <= 8 && len(c.data) >= 32*(c.word+1) {
				want := domain.Amount(new(big.Int).SetBytes(c.data[c.word*32 : (c.word+1)*32]).String())
				if (c.word == 7 && p.Reserve0 != want) || (c.word == 8 && p.Reserve1 != want) {
					return fmt.Errorf("stable balance mismatch word=%d", c.word)
				}
			}
			return nil
		},
	}
}

func TestStateReaderBalancerStable(t *testing.T) {
	t.Parallel()
	runStateReaderAtLeast(t, func() stateReader { return stateReaderBalancerStable(t) }, 600, 400)
}

func stateReaderV2Complete(t *testing.T) stateReader {
	// The complete-V2 transport is a real existing successful RPC fixture. It
	// is intentionally exercised through readV2Complete, not event decoders.
	base := loadCompleteV2OriginalBank(t)
	return stateReader{
		name: "v2-complete",
		transport: func() http.RoundTripper {
			return &rsvV2CompleteRPC{t: t, pair: base.account(t, base.Pool.PoolID).Code, factory: base.account(t, base.Pool.V2.Factory).Code, pool: base.Pool.PoolID, token0: base.Pool.Token0, token1: base.Pool.Token1, factoryAddr: base.Pool.V2.Factory, reserve0: big.NewInt(12345), reserve1: big.NewInt(67890), timestamp: 77, balance0: big.NewInt(111), balance1: big.NewInt(222), cumulative0: big.NewInt(333), cumulative1: big.NewInt(444)}
		},
		read: func(ctx context.Context, c *rpc.Client) (any, error) {
			a := Adapter{Client: c, Chain: config.Chain{Key: base.Pool.ChainKey}}
			return a.readV2Complete(ctx, base.config(), map[string]any{"blockHash": rsvBlockHash, "requireCanonical": true}, domain.BlockRef{ChainKey: base.Pool.ChainKey, Number: base.StateAnchor.Number, Hash: rsvBlockHash, ParentHash: base.StateAnchor.ParentHash, TimestampMS: base.StateAnchor.Timestamp * 1000})
		},
		ignored: func(r stateReply, c stateCorruption) string {
			if strings.Contains(r.params, rsvSelector("factory()")) || strings.Contains(r.params, rsvSelector("token0()")) || strings.Contains(r.params, rsvSelector("token1()")) {
				return "complete-V2 identity is admission-only and checked against config at v2_complete.go:56-119"
			}
			return ""
		},
		verify: func(_ stateReply, _ stateCorruption, got any) error {
			p := got.(domain.Pool)
			if p.Token0 == "" || p.Token1 == "" || p.Reserve0 == "0" || p.Reserve1 == "0" || p.V2 == nil || p.V2.Swap == nil {
				return fmt.Errorf("complete V2 nontrivial fields missing: %#v", p)
			}
			return nil
		},
	}
}

func TestStateReaderV2Complete(t *testing.T) {
	t.Parallel()
	// Independently verify every fixture value before corrupted reads.
	s := stateReaderV2Complete(t)
	client := rpc.New([]string{"memory://v2-complete-baseline"}, 5*time.Second, 1<<22)
	client.HTTP.Transport = s.transport()
	gotAny, err := s.read(context.Background(), client)
	if err != nil {
		t.Fatalf("v2-complete baseline read: %v", err)
	}
	got := gotAny.(domain.Pool)
	base := loadCompleteV2OriginalBank(t)
	if got.PoolID != base.Pool.PoolID || got.Token0 != base.Pool.Token0 || got.Token1 != base.Pool.Token1 ||
		got.Reserve0 != "12345" || got.Reserve1 != "67890" || got.V2 == nil || got.V2.Swap == nil ||
		got.V2.Swap.RawBalance0 != "111" || got.V2.Swap.RawBalance1 != "222" ||
		got.V2.Swap.Price0CumulativeLast != "333" || got.V2.Swap.Price1CumulativeLast != "444" ||
		got.V2.Swap.BlockTimestampLast != 77 {
		t.Fatalf("v2-complete baseline fields mismatch: %#v", got)
	}
	runStateReaderAtLeast(t, func() stateReader { return stateReaderV2Complete(t) }, 600, 400)
}

func TestStateReaderV3AndSingletonFixtures(t *testing.T) {
	t.Parallel()
	t.Run("v3", func(t *testing.T) {
		anchor := map[string]any{"blockHash": rsvBlockHash, "requireCanonical": true}
		codeBytes := []byte{0x60, 0x00, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3}
		digest := fmt.Sprintf("%x", sha256.Sum256(codeBytes))
		tr := &rsvV3RPC{t: t, pool: rsvPool, token0: rsvToken0, token1: rsvToken1, factory: "0x0000000000000000000000000000000000000004", code: "0x" + hex.EncodeToString(codeBytes), fee: 3000, spacing: 1, price: new(big.Int).Lsh(big.NewInt(1), 96), tick: 0, liquidity: new(big.Int).Lsh(big.NewInt(1), 100), feeProtocol: big.NewInt(7), bitmap: big.NewInt(0), mode: -1}
		s := stateReader{
			name:      "v3",
			transport: func() http.RoundTripper { return tr },
			read: func(ctx context.Context, c *rpc.Client) (any, error) {
				a := Adapter{Client: c, Chain: config.Chain{Key: "evm:1"}}
				p := config.PoolConfig{ID: rsvPool, Protocol: "uniswap-v3", Token0: rsvToken0, Token1: rsvToken1, FeeNumerator: 3000, FeeDenominator: 1000000, V3: &config.V3PoolConfig{ExpectedFactory: tr.factory, ExpectedCodeSHA256: digest, TickWordRadius: 0, MaxInitializedTicks: 100, MaxSteps: 100, TickReadConcurrency: 1}}
				return a.readV3Context(ctx, p, anchor, v3ReadContext{height: 123, bankUnixTimestamp: 1700000000})
			},
			ignored: func(r stateReply, c stateCorruption) string {
				if strings.Contains(r.params, "token0()") || strings.Contains(r.params, "token1()") {
					return "token identity words are admission-only and stored from PoolConfig at v3.go:308-470"
				}
				if strings.Contains(r.params, rsvSelector("slot0()")) && (c.word == 2 || c.word == 3 || c.word == 4 || c.word == 6) {
					return fmt.Sprintf("slot0 word %d is range/lock validation only and is not retained at v3.go:430-442", c.word)
				}
				return ""
			},
			verify: func(r stateReply, c stateCorruption, got any) error {
				p := got.(domain.Pool)
				if p.V3 == nil {
					return fmt.Errorf("V3 state mismatch %#v", p.V3)
				}
				if strings.Contains(r.params, rsvSelector("liquidity()")) && len(c.data) >= 32 && p.V3.Liquidity != domain.Amount(new(big.Int).SetBytes(c.data[:32]).String()) {
					return fmt.Errorf("V3 liquidity mismatch got=%s want=%s", p.V3.Liquidity, new(big.Int).SetBytes(c.data[:32]))
				}
				if strings.Contains(r.params, rsvSelector("slot0()")) && len(c.data) >= 64 {
					price := new(big.Int).SetBytes(c.data[:32]).String()
					tick, e := wordInt(c.data[32:64], 24)
					if e == nil && (p.V3.SqrtPriceX96 != domain.Amount(price) || int64(p.V3.Tick) != tick.Int64()) {
						return fmt.Errorf("V3 slot0 mismatch price=%s/%s tick=%d/%d", p.V3.SqrtPriceX96, price, p.V3.Tick, tick.Int64())
					}
				}
				return nil
			},
		}
		runStateReaderAtLeast(t, func() stateReader { return s }, 600, 400)
	})
}

func stateReaderPancake(t *testing.T) stateReader {
	regular := pancakeRandomCachedOriginal(t)
	rc := regular.Cases[2]
	s := pancakeRandomGenerate(rand.New(rand.NewSource(0x70616e63616b65)), rc.Config, pancakeRandomCloneCodes(regular.Deployment), false, 42)
	return stateReader{
		name: "pancake-lm",
		transport: func() http.RoundTripper {
			return &pancakeRandomRPC{state: s, calls: map[string]int{}, multicall: false}
		},
		read: func(ctx context.Context, c *rpc.Client) (any, error) {
			a := Adapter{Client: c, Chain: config.Chain{Key: s.block.ChainKey}}
			return a.readPancakeLm(ctx, s.cfg, s.anchor, s.block)
		},
		ignored: func(r stateReply, c stateCorruption) string {
			if strings.Contains(r.params, "eth_getCode") {
				return "Pancake runtime bytes are admission hashes at pancake_lm.go:93-110"
			}
			if strings.Contains(r.params, pancakeRandomSelector("token0()")) || strings.Contains(r.params, pancakeRandomSelector("token1()")) {
				return "Pancake token identity words are admission-only at pancake_lm.go:93-130"
			}
			if strings.Contains(r.params, "0x1526fe27") && c.word >= 6 {
				return "Pancake lmTicks observation tail words are traversal guards not retained state at pancake_lm.go:278-305"
			}
			return ""
		},
		verify: func(r stateReply, c stateCorruption, got any) error {
			p := got.(domain.Pool)
			if p.PancakeLm == nil || p.PancakeLm.Core == nil || p.PancakeLm.RawBalance0 == "0" || p.PancakeLm.RawBalance1 == "0" {
				return fmt.Errorf("Pancake state incomplete %#v", p.PancakeLm)
			}
			if strings.Contains(r.params, pancakeRandomSelector("slot0()")) && c.word == 5 && len(c.data) >= 6*32 {
				want := uint32(new(big.Int).SetBytes(c.data[5*32 : 6*32]).Uint64())
				if p.PancakeLm.FeeProtocol != want {
					return fmt.Errorf("Pancake fee protocol mismatch got=%d want=%d", p.PancakeLm.FeeProtocol, want)
				}
			}
			if strings.Contains(r.params, pancakeRandomSelector("feeGrowthGlobal0X128()")) && len(c.data) >= 32 {
				want := domain.Amount(new(big.Int).SetBytes(c.data[:32]).String())
				if p.PancakeLm.FeeGrowthGlobal0 != want {
					return fmt.Errorf("Pancake fee growth mismatch")
				}
			}
			if strings.Contains(r.params, pancakeRandomSelector("balanceOf(address)")) && len(c.data) >= 32 {
				want := domain.Amount(new(big.Int).SetBytes(c.data[:32]).String())
				if strings.Contains(r.params, s.cfg.Token0) && p.PancakeLm.RawBalance0 != want {
					return fmt.Errorf("Pancake raw balance0 mismatch")
				}
				if strings.Contains(r.params, s.cfg.Token1) && p.PancakeLm.RawBalance1 != want {
					return fmt.Errorf("Pancake raw balance1 mismatch")
				}
			}
			return nil
		},
	}
}

func TestStateReaderPancake(t *testing.T) {
	t.Parallel()
	runStateReaderAtLeast(t, func() stateReader { return stateReaderPancake(t) }, 600, 400)
}

func stateReaderSlipstream(t *testing.T) stateReader {
	variant := rsSlipVariants(t)[0]
	state := rsSlipGenerate(variant, rand.New(rand.NewSource(0x51a72026)), 17)
	reads, codes := rsSlipEncode(state, variant.deployment)
	return stateReader{
		name:      "slipstream",
		transport: func() http.RoundTripper { return &rsSlipTransport{t: t, state: state, reads: reads, codes: codes} },
		read: func(ctx context.Context, c *rpc.Client) (any, error) {
			a := Adapter{Client: c, Chain: config.Chain{Key: state.block.ChainKey, Pools: []config.PoolConfig{state.cfg}}}
			return a.readSlipstreamContext(ctx, state.cfg, map[string]any{"blockHash": state.block.Hash, "requireCanonical": true}, state.block, nil)
		},
		ignored: func(r stateReply, c stateCorruption) string {
			if strings.Contains(r.params, "eth_getCode") {
				return "Slipstream runtime code is admission-hash input at slipstream_context.go:17-90"
			}
			return ""
		},
		verify: func(r stateReply, c stateCorruption, got any) error {
			p := got.(domain.Pool)
			if p.SlipstreamContext == nil || p.SlipstreamContext.Core == nil || p.SlipstreamContext.Core.SqrtPriceX96 == "0" {
				return fmt.Errorf("Slipstream state incomplete %#v", p.SlipstreamContext)
			}
			if strings.Contains(r.params, rsvSelector("liquidity()")) && len(c.data) >= 32 {
				want := domain.Amount(new(big.Int).SetBytes(c.data[:32]).String())
				if p.SlipstreamContext.Core.Liquidity != want {
					return fmt.Errorf("Slipstream liquidity mismatch")
				}
			}
			if strings.Contains(r.params, rsvSelector("slot0()")) && len(c.data) >= 64 {
				price := domain.Amount(new(big.Int).SetBytes(c.data[:32]).String())
				tick, e := wordInt(c.data[32:64], 24)
				if e == nil && (p.SlipstreamContext.Core.SqrtPriceX96 != price || int64(p.SlipstreamContext.Core.Tick) != tick.Int64()) {
					return fmt.Errorf("Slipstream slot0 mismatch")
				}
			}
			if strings.Contains(r.params, rsvSelector("balanceOf(address)")) && len(c.data) >= 32 {
				want := domain.Amount(new(big.Int).SetBytes(c.data[:32]).String())
				if strings.Contains(r.params, state.cfg.Token0) && p.SlipstreamContext.RawBalance0 != want {
					return fmt.Errorf("Slipstream balance0 mismatch")
				}
				if strings.Contains(r.params, state.cfg.Token1) && p.SlipstreamContext.RawBalance1 != want {
					return fmt.Errorf("Slipstream balance1 mismatch")
				}
			}
			return nil
		},
	}
}

func TestStateReaderSlipstream(t *testing.T) {
	t.Parallel()
	runStateReaderAtLeast(t, func() stateReader { return stateReaderSlipstream(t) }, 600, 400)
}

func stateReaderComposable(t *testing.T) stateReader {
	s, _ := rcpFixture(rand.New(rand.NewSource(0x5c0abcde)), 17)
	// Corrupted identity words can legitimately redirect a later call. Leave
	// the fixture logger nil so such calls become RPC errors for the harness,
	// rather than terminating the test before the reader can reject them.
	s.t = nil
	return stateReader{
		name:      "balancer-composable-v6",
		transport: func() http.RoundTripper { return &rcpTransport{state: s} },
		read: func(ctx context.Context, c *rpc.Client) (any, error) {
			a := &Adapter{Client: c, Chain: config.Chain{Key: s.block.ChainKey}}
			return a.readMultiAsset(ctx, s.cfg, map[string]any{"blockHash": s.block.Hash, "requireCanonical": true}, s.block)
		},
		ignored: func(r stateReply, c stateCorruption) string {
			if strings.Contains(r.params, "eth_getCode") {
				return "composable code words are admission hashes at multi_asset.go:86-120"
			}
			for _, sig := range []string{"getVault()", "getPoolId()", "getPool(bytes32)", "getProtocolFeesCollector()", "getBptIndex()"} {
				if strings.Contains(r.params, rcpSelector(sig)) {
					return "composable identity/index words are admission checks at multi_asset.go:120-170"
				}
			}
			if strings.Contains(r.params, rcpSelector("getPausedState()")) {
				return "composable pause-window words are admission-only at multi_asset.go:120-170"
			}
			if strings.Contains(r.params, "0xb05f8e48") && (c.word == 1 || c.word == 2 || c.word == 3) {
				return "composable getPoolTokens metadata is used only for shape and identity checks at multi_asset.go:230-252"
			}
			if strings.Contains(r.params, rcpSelector("getPoolTokens(bytes32)")) && c.word != 3 && len(c.data) >= 128 {
				n := new(big.Int).SetBytes(c.data[96:128]).Uint64()
				if n <= 38 && c.word < int(5+n) {
					return "composable getPoolTokens offset/count/token metadata is used only for shape and identity checks at multi_asset.go:230-252"
				}
			}
			if strings.Contains(r.params, rcpSelector("getRateProviders()")) && c.word >= 2 {
				return "composable provider address words select cache calls and are not retained in pool state at multi_asset.go:145-185"
			}
			if strings.Contains(r.params, rcpSelector("getAmplificationParameter()")) && c.word == 1 {
				return "composable isUpdating word is validation metadata at multi_asset.go:235-255"
			}
			return ""
		},
		verify: func(r stateReply, c stateCorruption, got any) error {
			p := got.(domain.Pool)
			if p.MultiAsset == nil || p.MultiAsset.ComposableV6 == nil || len(p.MultiAsset.Assets) < 3 {
				return fmt.Errorf("composable state incomplete %#v", p.MultiAsset)
			}
			if strings.Contains(r.params, rcpSelector("getPoolTokens(bytes32)")) && c.word >= 0 && len(c.data) >= 64 {
				offset := int(new(big.Int).SetBytes(c.data[32:64]).Uint64() / 32)
				i := c.word - offset
				if i >= 0 && i < len(p.MultiAsset.Assets) && (c.word+1)*32 <= len(c.data) {
					want := domain.Amount(new(big.Int).SetBytes(c.data[c.word*32 : (c.word+1)*32]).String())
					if p.MultiAsset.Assets[i].Balance != want {
						return fmt.Errorf("composable balance[%d] mismatch got=%s want=%s", i, p.MultiAsset.Assets[i].Balance, want)
					}
				}
			}
			if strings.Contains(r.params, rcpSelector("getSwapFeePercentage()")) && len(c.data) >= 32 {
				want := new(big.Int).SetBytes(c.data[:32]).Uint64()
				if p.FeeNumerator != want {
					return fmt.Errorf("composable fee mismatch got=%d want=%d", p.FeeNumerator, want)
				}
			}
			if strings.Contains(r.params, rcpSelector("getAmplificationParameter()")) && len(c.data) >= 32 {
				want := domain.Amount(new(big.Int).SetBytes(c.data[:32]).String())
				if p.MultiAsset.Amplification != want {
					return fmt.Errorf("composable amp mismatch got=%s want=%s", p.MultiAsset.Amplification, want)
				}
			}
			return nil
		},
	}
}

func TestStateReaderComposable(t *testing.T) {
	t.Parallel()
	runStateReaderAtLeast(t, func() stateReader { return stateReaderComposable(t) }, 600, 400)
}

func stateReaderLFJ(t *testing.T) stateReader {
	data := lfjFixture(t)
	base := data.Cases[0]
	block := domain.BlockRef{ChainKey: base.Pool.ChainKey, Number: 100, Hash: rsbLFJHash, TimestampMS: 1700000000000}
	params := big.NewInt(0)
	for _, f := range [][3]uint64{{0, 16, 1}, {16, 12, 0}, {28, 12, 1}, {40, 14, 10}, {54, 24, 1}, {78, 14, 1}, {92, 20, 1}, {112, 20, 1}, {132, 20, 1}, {152, 24, 1}, {176, 40, 1}} {
		params = rsbPackField(params, uint(f[0]), uint(f[1]), f[2])
	}
	params = rsbPackField(params, 216, 16, 2)
	params = rsbPackField(params, 232, 24, 100)
	bins := []domain.LfjBin{
		{ID: 100, Reserve0: "123456789", Reserve1: "987654321", TotalShares: "111111"},
		{ID: 200, Reserve0: "222222222", Reserve1: "333333333", TotalShares: "222222"},
	}
	raw0 := new(big.Int).SetInt64(123456789 + 222222222)
	raw1 := new(big.Int).SetInt64(987654321 + 333333333)
	fee0, fee1 := big.NewInt(17), big.NewInt(19)
	reserves := new(big.Int).Add(new(big.Int).Lsh(new(big.Int).Add(raw1, fee1), 128), new(big.Int).Add(raw0, fee0))
	fees := new(big.Int).Add(new(big.Int).Lsh(new(big.Int).Set(fee1), 128), fee0)
	oracle := map[uint64]*big.Int{12: rsbPackField(big.NewInt(0), 0, 16, 8), 13: rsbPackField(big.NewInt(0), 0, 16, 8)}
	s := &rsbLFJWholeState{base: base, params: params, reserves: reserves, fees: fees, active: 100, bins: bins, oracle: oracle, blockHash: block.Hash}
	return stateReader{
		name:      "lfj-v2.1",
		transport: func() http.RoundTripper { return &rsbLFJWholeTransport{s: s, deployment: data.Deployment} },
		read: func(ctx context.Context, c *rpc.Client) (any, error) {
			a := &Adapter{Client: c, Chain: config.Chain{Key: block.ChainKey}}
			return a.readLfj(ctx, base.Config, map[string]any{"blockHash": block.Hash, "requireCanonical": true}, block)
		},
		ignored: func(r stateReply, c stateCorruption) string {
			if r.method == "eth_getCode" {
				return "LFJ runtime and token code bytes are admission hashes at lfj.go:80-110"
			}
			return ""
		},
		verify: func(r stateReply, c stateCorruption, got any) error {
			p := got.(domain.Pool)
			if p.Lfj == nil || len(p.Lfj.Bins) < 2 {
				return fmt.Errorf("LFJ state incomplete %#v", p.Lfj)
			}
			wantBins := map[uint32]domain.LfjBin{
				100: {ID: 100, Reserve0: "123456789", Reserve1: "987654321", TotalShares: "111111"},
				200: {ID: 200, Reserve0: "222222222", Reserve1: "333333333", TotalShares: "222222"},
			}
			if strings.Contains(r.params, rsbSelector("getBin(uint24)")) && len(c.data) >= 96 {
				x := new(big.Int).SetBytes(c.data[:32]).String()
				y := new(big.Int).SetBytes(c.data[32:64]).String()
				shares := new(big.Int).SetBytes(c.data[64:96]).String()
				var id uint32
				var rawArgs []json.RawMessage
				if json.Unmarshal([]byte(r.params), &rawArgs) == nil && len(rawArgs) > 0 {
					var first map[string]string
					_ = json.Unmarshal(rawArgs[0], &first)
					data := first["data"]
					if len(data) >= 64 {
						if n, ok := new(big.Int).SetString(data[len(data)-64:], 16); ok {
							id = uint32(n.Uint64())
						}
					}
				}
				if _, ok := wantBins[id]; !ok {
					return fmt.Errorf("LFJ bin %d missing from independent fixture", id)
				}
				wantBins[id] = domain.LfjBin{ID: id, Reserve0: domain.Amount(x), Reserve1: domain.Amount(y), TotalShares: domain.Amount(shares)}
			}
			if len(p.Lfj.Bins) != len(wantBins) {
				return fmt.Errorf("LFJ bin count mismatch got=%d want=%d", len(p.Lfj.Bins), len(wantBins))
			}
			for _, b := range p.Lfj.Bins {
				want, ok := wantBins[b.ID]
				if !ok || b != want {
					return fmt.Errorf("LFJ bin %d mismatch got=%#v want=%#v", b.ID, b, want)
				}
			}
			if strings.Contains(r.params, "0x4") && len(c.data) >= 32 {
				want := domain.Amount(new(big.Int).SetBytes(c.data[:32]).String())
				if p.Lfj.Parameters != want {
					return fmt.Errorf("LFJ params mismatch got=%s want=%s", p.Lfj.Parameters, want)
				}
			}
			return nil
		},
	}
}

func TestStateReaderLFJ(t *testing.T) {
	t.Parallel()
	s := stateReaderLFJ(t)
	client := rpc.New([]string{"memory://lfj-baseline"}, 5*time.Second, 1<<22)
	client.HTTP.Transport = s.transport()
	gotAny, err := s.read(context.Background(), client)
	if err != nil {
		t.Fatalf("LFJ baseline read: %v", err)
	}
	got := gotAny.(domain.Pool)
	if got.Lfj == nil || len(got.Lfj.Bins) != 2 {
		t.Fatalf("LFJ baseline bins missing: %#v", got.Lfj)
	}
	wantBins := []domain.LfjBin{{ID: 100, Reserve0: "123456789", Reserve1: "987654321", TotalShares: "111111"}, {ID: 200, Reserve0: "222222222", Reserve1: "333333333", TotalShares: "222222"}}
	for i, want := range wantBins {
		if got.Lfj.Bins[i] != want {
			t.Fatalf("LFJ baseline bin %d mismatch got=%#v want=%#v", i, got.Lfj.Bins[i], want)
		}
	}
	if got.Lfj.RawReserve0 != "345679028" || got.Lfj.RawReserve1 != "1320987673" || got.Lfj.ProtocolFees0 != "17" || got.Lfj.ProtocolFees1 != "19" || got.Lfj.BinStep != 20 || got.Lfj.MaxBins != 16 || got.Lfj.MaxSteps != 64 {
		t.Fatalf("LFJ baseline scalar mismatch: %#v", got.Lfj)
	}
	runStateReaderAtLeast(t, func() stateReader { return stateReaderLFJ(t) }, 600, 400)
}

func stateReaderTrident(t *testing.T) stateReader {
	s := rsbTridentFixture(rand.New(rand.NewSource(0x7a1de7)), 17)
	return stateReader{
		name:      "trident-bentobox",
		transport: func() http.RoundTripper { return &rsbTridentTransport{state: s} },
		read: func(ctx context.Context, c *rpc.Client) (any, error) {
			a := &Adapter{Client: c, Chain: config.Chain{Key: s.block.ChainKey}}
			return a.ReadTridentConstantProduct(ctx, s.request, s.block)
		},
		ignored: func(r stateReply, c stateCorruption) string {
			if r.method == "eth_getCode" {
				return "Trident contract and token code bytes are admission hashes at trident_constant_product.go:45-100"
			}
			if strings.Contains(r.params, rsbTridentSelector("poolIdentifier()")) {
				return "Trident pool identifier is a fixed layout admission marker at trident_constant_product.go:110-130"
			}
			return ""
		},
		verify: func(r stateReply, c stateCorruption, got any) error {
			st := got.(domain.TridentState)
			if len(st.Tokens) != 2 || st.Tokens[0].ReserveShares == "0" || st.Tokens[1].ReserveShares == "0" {
				return fmt.Errorf("Trident state incomplete %#v", st)
			}
			for _, sig := range []string{"getReserves()", "price0CumulativeLast()", "price1CumulativeLast()"} {
				if strings.Contains(r.params, rsbTridentSelector(sig)) && ((sig == "getReserves()" && len(c.data) >= 96) || (sig != "getReserves()" && len(c.data) >= 32)) {
					want := domain.Amount(new(big.Int).SetBytes(c.data[:32]).String())
					if sig == "getReserves()" && st.BlockTimestampLast != uint32(new(big.Int).SetBytes(c.data[64:96]).Uint64()) {
						return fmt.Errorf("Trident timestamp mismatch")
					}
					if sig == "price0CumulativeLast()" && st.Tokens[0].PriceCumulativeLast != want {
						return fmt.Errorf("Trident cumulative0 mismatch")
					}
					if sig == "price1CumulativeLast()" && st.Tokens[1].PriceCumulativeLast != want {
						return fmt.Errorf("Trident cumulative1 mismatch")
					}
				}
			}
			return nil
		},
	}
}

func TestStateReaderTrident(t *testing.T) {
	t.Parallel()
	s := rsbTridentFixture(rand.New(rand.NewSource(0x7a1de7)), 17)
	reader := stateReaderTrident(t)
	client := rpc.New([]string{"memory://trident-baseline"}, 5*time.Second, 1<<22)
	client.HTTP.Transport = reader.transport()
	gotAny, err := reader.read(context.Background(), client)
	if err != nil {
		t.Fatalf("Trident baseline read: %v", err)
	}
	got := gotAny.(domain.TridentState)
	for i := 0; i < 2; i++ {
		if got.Tokens[i].ReserveShares != domain.Amount(s.reserves[i].String()) ||
			got.Tokens[i].BalanceShares != domain.Amount(s.shares[i].String()) ||
			got.Tokens[i].Elastic != domain.Amount(s.elastic[i].String()) ||
			got.Tokens[i].Base != domain.Amount(s.base[i].String()) ||
			got.Tokens[i].LiquidBalance != domain.Amount(s.liquid[i].String()) ||
			got.Tokens[i].PriceCumulativeLast != domain.Amount(s.cumulative[i].String()) {
			t.Fatalf("Trident baseline token %d mismatch: %#v", i, got.Tokens[i])
		}
		if s.reserves[i].Cmp(s.shares[i]) == 0 {
			t.Fatalf("Trident fixture reserve/share values unexpectedly equal for token %d", i)
		}
	}
	if got.BlockTimestampLast != s.timestamp {
		t.Fatalf("Trident baseline timestamp mismatch got=%d want=%d", got.BlockTimestampLast, s.timestamp)
	}
	runStateReaderAtLeast(t, func() stateReader { return stateReaderTrident(t) }, 600, 400)
}

func stateReaderInfinityBin(t *testing.T) stateReader {
	case0 := rssNewBin(t, rssBinTemplates(t), 0xb17011, 5)
	clone := func() *rssRPC {
		base := rssNewRPC(t)
		base.results = make(map[rssKey]string, len(case0.rpc.results))
		for k, v := range case0.rpc.results {
			base.results[k] = v
		}
		return base
	}
	return stateReader{
		name:      "infinity-bin",
		transport: func() http.RoundTripper { return &stateReaderRSSRPC{base: clone()} },
		read: func(ctx context.Context, c *rpc.Client) (any, error) {
			a := &Adapter{Client: c, Chain: config.Chain{Key: case0.block.ChainKey}}
			return a.readInfinityBin(ctx, case0.cfg, rssAnchor(), case0.block)
		},
		ignored: func(r stateReply, c stateCorruption) string {
			if r.method == "eth_getCode" {
				return "Infinity Bin manager, vault and token code bytes are admission hashes at infinity_bin.go:30-70"
			}
			if strings.Contains(r.params, rssSelector("vault()")) || strings.Contains(r.params, rssSelector("paused()")) || strings.Contains(r.params, rssSelector("isAppRegistered(address)")) {
				return "Infinity Bin manager/vault admission words are validation-only at infinity_bin.go:70-130"
			}
			if strings.Contains(r.params, rssSelector("getBin(bytes32,uint24)")) && c.word == 2 {
				return "Infinity Bin getBin word 2 is liquidity metadata excluded from InfinityBinEntry at infinity_bin.go:266-295"
			}
			return ""
		},
		verify: func(r stateReply, c stateCorruption, got any) error {
			p := got.(domain.Pool)
			if p.InfinityBin == nil || len(p.InfinityBin.Bins) == 0 {
				return fmt.Errorf("Infinity Bin state incomplete %#v", p.InfinityBin)
			}
			if strings.Contains(r.params, rssSelector("getSlot0(bytes32)")) && len(c.data) >= 32 {
				want := new(big.Int).SetBytes(c.data[:32]).Uint64()
				if uint64(p.InfinityBin.ActiveID) != want {
					return fmt.Errorf("Infinity Bin active id mismatch got=%d want=%d", p.InfinityBin.ActiveID, want)
				}
			}
			want := make(map[uint32]domain.InfinityBinEntry, len(case0.want.InfinityBin.Bins))
			for _, b := range case0.want.InfinityBin.Bins {
				want[b.ID] = b
			}
			if strings.Contains(r.params, rssSelector("getBin(bytes32,uint24)")) && len(c.data) >= 128 {
				var rawArgs []json.RawMessage
				if json.Unmarshal([]byte(r.params), &rawArgs) == nil && len(rawArgs) > 0 {
					var first map[string]string
					_ = json.Unmarshal(rawArgs[0], &first)
					data := first["data"]
					if len(data) >= 64+8 {
						id, ok := new(big.Int).SetString(data[len(data)-64:], 16)
						if ok {
							entry := want[uint32(id.Uint64())]
							entry.Reserve0 = domain.Amount(new(big.Int).SetBytes(c.data[:32]).String())
							entry.Reserve1 = domain.Amount(new(big.Int).SetBytes(c.data[32:64]).String())
							entry.TotalShares = domain.Amount(new(big.Int).SetBytes(c.data[96:128]).String())
							want[entry.ID] = entry
						}
					}
				}
			}
			for _, b := range p.InfinityBin.Bins {
				expected, ok := want[b.ID]
				if !ok || b.Reserve0 != expected.Reserve0 || b.Reserve1 != expected.Reserve1 || b.TotalShares != expected.TotalShares {
					return fmt.Errorf("Infinity Bin bin %d mismatch got=%#v want=%#v", b.ID, b, expected)
				}
			}
			return nil
		},
	}
}

func TestStateReaderInfinityBin(t *testing.T) {
	t.Parallel()
	base := stateReaderInfinityBin(t)
	case0 := rssNewBin(t, rssBinTemplates(t), 0xb17011, 5)
	assertStateReaderBaseline(t, base, case0.want)
	runStateReaderAtLeast(t, func() stateReader { return stateReaderInfinityBin(t) }, 600, 400)
}

func stateReaderManaged(t *testing.T) stateReader {
	a0, s := rsvManagedFixtureNoPort(t, 0, nil)
	n := rsvManagedRandomNumbers(rand.New(rand.NewSource(0x6d6e67)), 1767225600, 26)
	n.balances[0] = big.NewInt(123456789)
	n.balances[1] = big.NewInt(987654321)
	n.managed[0] = big.NewInt(1234567)
	n.managed[1] = big.NewInt(7654321)
	n.cash[0] = new(big.Int).Sub(n.balances[0], n.managed[0])
	n.cash[1] = new(big.Int).Sub(n.balances[1], n.managed[1])
	n.lastBlock = 26
	n.aum = big.NewInt(123456789012345)
	n.fee = big.NewInt(1234567890123)
	rsvManagedNormalize(n, 1767225600)
	rsvManagedApplyNumbers(s, n)
	// Corruption can turn an address word into a nearby target before the
	// reader reaches its code-hash admission. Seed those finite one-bit/zero/all
	// ones variants with an invalid code so the production reader returns its
	// normal hash error instead of the fixture treating the target as unknown.
	for _, raw := range s.Calls {
		b, e := hex.DecodeString(strings.TrimPrefix(raw, "0x"))
		if e != nil {
			continue
		}
		for off := 0; off+32 <= len(b); off += 32 {
			w := b[off : off+32]
			for _, v := range []*big.Int{new(big.Int).SetBytes(w), new(big.Int).Add(new(big.Int).SetBytes(w), big.NewInt(1)), big.NewInt(0), new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 160), big.NewInt(1))} {
				addr := "0x" + fmt.Sprintf("%040x", new(big.Int).And(v, new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 160), big.NewInt(1))))
				if _, exists := s.Codes[addr]; !exists {
					s.Codes[addr] = "0x"
				}
			}
		}
	}
	_ = a0
	return stateReader{
		name:      "balancer-managed-v2",
		transport: func() http.RoundTripper { return rsvManagedRT{t: t, s: s} },
		read: func(ctx context.Context, c *rpc.Client) (any, error) {
			a := a0
			a.Client = c
			_, pools, err := a.ReadState(ctx, s.Header["number"].(string), false)
			if err != nil {
				return nil, err
			}
			if len(pools) != 1 {
				return nil, fmt.Errorf("managed reader returned %d pools", len(pools))
			}
			return pools[0], nil
		},
		ignored: func(r stateReply, c stateCorruption) string {
			if r.method == "eth_getCode" {
				return "Managed V2 runtime and dependency code are admission hashes at managed_v2.go:190-240"
			}
			return ""
		},
		verify: func(r stateReply, c stateCorruption, got any) error {
			p := got.(domain.Pool)
			if p.MultiAsset == nil || p.MultiAsset.ManagedV2 == nil || len(p.MultiAsset.Assets) < 2 {
				return fmt.Errorf("managed state incomplete %#v", p.MultiAsset)
			}
			if strings.Contains(r.params, rsvBalSelector("getPoolTokens(bytes32)")) && c.word >= 8 && c.word < 11 && len(c.data) >= (c.word+1)*32 {
				i := c.word - 8
				want := domain.Amount(new(big.Int).SetBytes(c.data[c.word*32 : (c.word+1)*32]).String())
				if p.MultiAsset.Assets[i].Balance != want {
					return fmt.Errorf("managed balance mismatch index=%d got=%s want=%s", i, p.MultiAsset.Assets[i].Balance, want)
				}
			}
			if strings.Contains(r.params, rsvBalSelector("getSwapFeePercentage()")) && len(c.data) >= 32 {
				want := new(big.Int).SetBytes(c.data[:32]).Uint64()
				if p.FeeNumerator != want {
					return fmt.Errorf("managed fee mismatch got=%d want=%d", p.FeeNumerator, want)
				}
			}
			if strings.Contains(r.params, rsvBalSelector("getScalingFactors()")) && c.word >= 2 && c.word < 4 && len(c.data) >= (c.word+1)*32 {
				i := c.word - 2
				want := domain.Amount(new(big.Int).SetBytes(c.data[c.word*32 : (c.word+1)*32]).String())
				if p.MultiAsset.Assets[i].Scaling != want {
					return fmt.Errorf("managed scaling mismatch index=%d", i)
				}
			}
			return nil
		},
	}
}

func TestStateReaderManaged(t *testing.T) {
	t.Parallel()
	runStateReaderAtLeast(t, func() stateReader { return stateReaderManaged(t) }, 600, 400)
}

func stateReaderSingletonCase(t *testing.T, protocol string) rssCLCase {
	case0 := rssMakeCL(t, protocol, 7)
	fee0, fee1 := uint32(37), uint32(113)
	if protocol == "uniswap-v4" && (fee0 > 1000 || fee1 > 1000) {
		t.Fatal("protocol fee exceeds V4 limit")
	}
	if protocol == "pancake-infinity-cl" && (fee0 > 4000 || fee1 > 4000) {
		t.Fatal("protocol fee exceeds Infinity CL limit")
	}
	packed := uint32(fee1*4096 + fee0)
	if protocol == "uniswap-v4" {
		value := case0.node.results[case0.slot]
		if len(value) != 66 {
			t.Fatalf("unexpected V4 slot encoding length %d", len(value))
		}
		value = value[:2+12] + fmt.Sprintf("%06x", packed) + value[2+18:]
		case0.node.results[case0.slot] = value
	} else {
		value := case0.node.results[case0.slot]
		if len(value) != 2+4*64 {
			t.Fatalf("unexpected Infinity slot encoding length %d", len(value))
		}
		value = value[:2+2*64] + rssWord(new(big.Int).SetUint64(uint64(packed))) + value[2+3*64:]
		case0.node.results[case0.slot] = value
	}
	case0.want.SingletonCL.ProtocolFee0 = fee0
	case0.want.SingletonCL.ProtocolFee1 = fee1
	return case0
}

func stateReaderSingleton(t *testing.T, protocol string) stateReader {
	case0 := stateReaderSingletonCase(t, protocol)
	clone := func() *rssRPC {
		out := rssNewRPC(t)
		out.results = make(map[rssKey]string, len(case0.node.results))
		for k, v := range case0.node.results {
			out.results[k] = v
		}
		return out
	}
	return stateReader{
		name:      protocol,
		transport: func() http.RoundTripper { return &stateReaderRSSRPC{base: clone()} },
		read: func(ctx context.Context, c *rpc.Client) (any, error) {
			a := Adapter{Client: c, Chain: config.Chain{Key: rssChain}}
			return a.readSingletonCL(ctx, case0.cfg, rssAnchor())
		},
		ignored: func(r stateReply, c stateCorruption) string {
			if strings.Contains(r.params, "eth_getCode") {
				return "singleton manager code is an admission hash at singleton.go:173-220"
			}
			if strings.Contains(r.params, "0x5aa208a4") && c.word >= 2 {
				return "Infinity CL bitmap window metadata words are traversal bounds, not retained liquidity, at singleton.go:330-380"
			}
			return ""
		},
		verify: func(r stateReply, c stateCorruption, got any) error {
			p := got.(domain.Pool)
			if p.SingletonCL == nil || p.SingletonCL.Core.SqrtPriceX96 == "0" || p.SingletonCL.Core.Liquidity == "0" {
				return fmt.Errorf("singleton state incomplete %#v", p.SingletonCL)
			}
			base := case0.want.SingletonCL
			if base == nil {
				return fmt.Errorf("singleton baseline missing")
			}
			var callData string
			var rawCallArgs []json.RawMessage
			if json.Unmarshal([]byte(r.params), &rawCallArgs) == nil && len(rawCallArgs) > 0 {
				var firstCall map[string]string
				if json.Unmarshal(rawCallArgs[0], &firstCall) == nil {
					callData = firstCall["data"]
				}
			}
			isSlot := strings.HasPrefix(callData, rssSelector("getSlot0(bytes32)")) || (p.Protocol == "uniswap-v4" && callData == case0.slot.data)
			isLiquidity := strings.HasPrefix(callData, rssSelector("getLiquidity(bytes32)")) || (p.Protocol == "uniswap-v4" && callData == case0.liquidity.data)
			isTick := strings.HasPrefix(callData, rssSelector("getPoolTickInfo(bytes32,int24)"))
			isV4Tick := false
			var v4TickID int32
			if strings.HasPrefix(callData, rssSelector("extsload(bytes32)")) && !isSlot && !isLiquidity {
				for _, wantTick := range base.Core.Ticks {
					netValue, ok := new(big.Int).SetString(wantTick.LiquidityNet, 10)
					if !ok {
						return fmt.Errorf("invalid baseline V4 tick net %q", wantTick.LiquidityNet)
					}
					raw := "0x" + rssCLTick(true, wantTick.LiquidityGross.Big(), netValue)
					for key, value := range case0.node.results {
						if key.method == "eth_call" && key.data == callData && value == raw {
							isV4Tick = true
							v4TickID = wantTick.Tick
						}
					}
				}
			}
			isBitmap := strings.HasPrefix(callData, rssSelector("getPoolBitmapInfo(bytes32,int16)")) || (strings.HasPrefix(callData, rssSelector("extsload(bytes32)")) && !isSlot && !isLiquidity && !isV4Tick)
			if !isSlot {
				if p.SingletonCL.ProtocolFee0 != base.ProtocolFee0 || p.SingletonCL.ProtocolFee1 != base.ProtocolFee1 || p.SingletonCL.LPFee != base.LPFee || p.SingletonCL.Core.SqrtPriceX96 != base.Core.SqrtPriceX96 || p.SingletonCL.Core.Tick != base.Core.Tick {
					return fmt.Errorf("singleton baseline slot fields changed unexpectedly")
				}
			}
			if !isLiquidity && p.SingletonCL.Core.Liquidity != base.Core.Liquidity {
				return fmt.Errorf("singleton baseline liquidity changed unexpectedly")
			}
			if isSlot && p.Protocol != "uniswap-v4" && len(c.data) >= 4*32 {
				price := domain.Amount(new(big.Int).SetBytes(c.data[:32]).String())
				tick, err := wordInt(c.data[32:64], 24)
				fees := new(big.Int).SetBytes(c.data[64:96]).Uint64()
				lp := new(big.Int).SetBytes(c.data[96:128]).Uint64()
				if err == nil && (p.SingletonCL.Core.SqrtPriceX96 != price || int64(p.SingletonCL.Core.Tick) != tick.Int64() || p.SingletonCL.ProtocolFee0 != uint32(fees&0xfff) || p.SingletonCL.ProtocolFee1 != uint32((fees>>12)&0xfff) || p.SingletonCL.LPFee != uint32(lp)) {
					return fmt.Errorf("singleton slot mismatch")
				}
			}
			// V4 packs LP fee, protocol fees, signed tick, and price into one
			// extsload word. Decode the exact wire layout independently so a
			// ProtocolFee0/1 swap cannot be accepted as an unchanged state.
			if protocol == "uniswap-v4" && strings.Contains(r.params, case0.slot.data) && len(c.data) == 32 {
				price := domain.Amount(new(big.Int).SetBytes(c.data[12:]).String())
				tickN := new(big.Int).SetBytes(c.data[9:12])
				if c.data[9]&0x80 != 0 {
					tickN.Sub(tickN, big.NewInt(1<<24))
				}
				fees := new(big.Int).SetBytes(c.data[6:9]).Uint64()
				lp := new(big.Int).SetBytes(c.data[3:6]).Uint64()
				if p.SingletonCL.Core.SqrtPriceX96 != price || int64(p.SingletonCL.Core.Tick) != tickN.Int64() ||
					p.SingletonCL.ProtocolFee0 != uint32(fees&0xfff) || p.SingletonCL.ProtocolFee1 != uint32((fees>>12)&0xfff) ||
					p.SingletonCL.LPFee != uint32(lp) {
					return fmt.Errorf("singleton v4 slot mismatch price=%s/%s tick=%d/%d fee=%d/%d lp=%d/%d raw=%x", p.SingletonCL.Core.SqrtPriceX96, price, p.SingletonCL.Core.Tick, tickN.Int64(), p.SingletonCL.ProtocolFee0, uint32(fees&0xfff), p.SingletonCL.LPFee, uint32(lp), c.data)
				}
			} else if isSlot && p.Protocol == "uniswap-v4" && len(c.data) == 32 {
				price := domain.Amount(new(big.Int).SetBytes(c.data[12:]).String())
				tick := new(big.Int).SetBytes(c.data[9:12])
				if c.data[9]&128 != 0 {
					tick.Sub(tick, big.NewInt(1<<24))
				}
				fees := new(big.Int).SetBytes(c.data[6:9]).Uint64()
				lp := new(big.Int).SetBytes(c.data[3:6]).Uint64()
				if p.SingletonCL.Core.SqrtPriceX96 != price || int64(p.SingletonCL.Core.Tick) != tick.Int64() || p.SingletonCL.ProtocolFee0 != uint32(fees&0xfff) || p.SingletonCL.ProtocolFee1 != uint32((fees>>12)&0xfff) || p.SingletonCL.LPFee != uint32(lp) {
					return fmt.Errorf("singleton V4 slot mismatch")
				}
			}
			if isLiquidity && p.Protocol != "uniswap-v4" && len(c.data) >= 32 && p.SingletonCL.Core.Liquidity != domain.Amount(new(big.Int).SetBytes(c.data[:32]).String()) {
				return fmt.Errorf("singleton liquidity mismatch")
			}
			if isLiquidity && p.Protocol == "uniswap-v4" && len(c.data) >= 32 && p.SingletonCL.Core.Liquidity != domain.Amount(new(big.Int).SetBytes(c.data[:32]).String()) {
				return fmt.Errorf("singleton V4 liquidity mismatch")
			}
			if !isTick && !isBitmap && !isV4Tick {
				if len(p.SingletonCL.Core.Ticks) != len(base.Core.Ticks) {
					return fmt.Errorf("singleton tick count changed unexpectedly slot=%v liquidity=%v tick=%v bitmap=%v data=%s", isSlot, isLiquidity, isTick, isBitmap, callData)
				}
				for i := range base.Core.Ticks {
					if p.SingletonCL.Core.Ticks[i] != base.Core.Ticks[i] {
						return fmt.Errorf("singleton tick %d changed unexpectedly slot=%v liquidity=%v tick=%v bitmap=%v data=%s selector=%s protocol=%s", i, isSlot, isLiquidity, isTick, isBitmap, callData, rssSelector("extsload(bytes32)"), p.Protocol)
					}
				}
			}
			if isV4Tick && len(c.data) == 32 {
				net := new(big.Int).SetBytes(c.data[:16])
				if c.data[0]&0x80 != 0 {
					net.Sub(net, new(big.Int).Lsh(big.NewInt(1), 128))
				}
				gross := domain.Amount(new(big.Int).SetBytes(c.data[16:]).String())
				found := false
				for _, tick := range p.SingletonCL.Core.Ticks {
					if tick.Tick == v4TickID {
						if tick.LiquidityGross != gross || tick.LiquidityNet != net.String() {
							return fmt.Errorf("singleton V4 tick %d mismatch", v4TickID)
						}
						found = true
					} else {
						baseline := false
						for _, wantTick := range base.Core.Ticks {
							if tick.Tick == wantTick.Tick && tick == wantTick {
								baseline = true
								break
							}
						}
						if !baseline {
							return fmt.Errorf("singleton unchanged V4 tick %d mismatch", tick.Tick)
						}
					}
				}
				if !found {
					return fmt.Errorf("singleton V4 tick %d missing", v4TickID)
				}
			}
			if isTick && len(c.data) >= 64 {
				gross := domain.Amount(new(big.Int).SetBytes(c.data[:32]).String())
				net, err := wordInt(c.data[32:64], 256)
				if err == nil {
					found := false
					for _, tick := range p.SingletonCL.Core.Ticks {
						if tick.LiquidityGross == gross && tick.LiquidityNet == net.String() {
							found = true
							continue
						}
						baseline := false
						for _, wantTick := range base.Core.Ticks {
							if tick.Tick == wantTick.Tick && tick == wantTick {
								baseline = true
								break
							}
						}
						if !baseline {
							return fmt.Errorf("singleton unchanged tick %d mismatch", tick.Tick)
						}
					}
					if !found {
						return fmt.Errorf("singleton tick missing")
					}
				}
			}
			return nil
		},
	}
}

func TestStateReaderV4AndInfinityCL(t *testing.T) {
	t.Parallel()
	for _, protocol := range []string{"uniswap-v4", "pancake-infinity-cl"} {
		case0 := stateReaderSingletonCase(t, protocol)
		assertStateReaderBaseline(t, stateReaderSingleton(t, protocol), case0.want)
	}
	runStateReaderAtLeast(t, func() stateReader { return stateReaderSingleton(t, "uniswap-v4") }, 600, 400)
	runStateReaderAtLeast(t, func() stateReader { return stateReaderSingleton(t, "pancake-infinity-cl") }, 600, 400)
}

func stateReaderCurveCrypto(t *testing.T, ramp bool) stateReader {
	raw, err := os.ReadFile("../../../test/contracts/curve-crypto-runtime-template.json")
	if err != nil {
		t.Fatal(err)
	}
	var fixture struct {
		Template string `json:"runtime_template_hex"`
		LP       string `json:"lp_runtime_hex"`
	}
	if err := json.Unmarshal(raw, &fixture); err != nil {
		t.Fatal(err)
	}
	template, err := hex.DecodeString(fixture.Template)
	if err != nil {
		t.Fatal(err)
	}
	lpCode, err := hex.DecodeString(fixture.LP)
	if err != nil {
		t.Fatal(err)
	}
	addr := func(i int) string { return fmt.Sprintf("0x%040x", i) }
	word := func(n *big.Int) string { return rssWord(n) }
	one := new(big.Int).Exp(big.NewInt(10), big.NewInt(18), nil)
	balance := new(big.Int).Exp(big.NewInt(10), big.NewInt(24), nil)
	tail := make([]byte, curveCryptoImmutableBytes)
	for i, v := range []*big.Int{big.NewInt(99), big.NewInt(1), big.NewInt(2), big.NewInt(1), big.NewInt(1)} {
		v.FillBytes(tail[i*32 : (i+1)*32])
	}
	code := append(append([]byte{}, template...), tail...)
	pool := addr(50)
	lp := addr(99)
	token0, token1 := addr(1), addr(2)
	tokenCode := []byte{0x60, 2, 0x55}
	poolHash := sha256.Sum256(code[:curveCryptoRuntimeBytes])
	// The production adapter pins the template digest and the complete code
	// digest independently. The fixture's expected code is the complete hash.
	fullHash := sha256.Sum256(code)
	tokenHash := sha256.Sum256(tokenCode)
	v := &config.MultiAssetConfig{
		ExpectedCodeSHA256: hex.EncodeToString(fullHash[:]), TokenPolicy: "standard-no-bpt",
		ExpectedLPToken: lp, ExpectedLPTokenCodeSHA256: domain.CurveCryptoLPCodeSHA256,
		Tokens: []config.MultiTokenConfig{{Token: token0, ExpectedCodeSHA256: hex.EncodeToString(tokenHash[:])}, {Token: token1, ExpectedCodeSHA256: hex.EncodeToString(tokenHash[:])}},
	}
	protocol := "curve-crypto2-full"
	if ramp {
		protocol = "curve-crypto2-ramp"
	}
	p := config.PoolConfig{ID: pool, Protocol: protocol, Token0: token0, Token1: token1, FeeNumerator: 3000000, FeeDenominator: 10000000000, MultiAsset: v}
	if hex.EncodeToString(poolHash[:]) != curveCryptoRuntimeSHA256 {
		t.Fatalf("curve crypto template digest mismatch fixture=%x production=%s", poolHash, curveCryptoRuntimeSHA256)
	}
	packed := new(big.Int).Or(new(big.Int).Lsh(big.NewInt(400000), 128), big.NewInt(145000000000000))
	slots := map[uint64]*big.Int{
		1: one, 2: one, 3: one, 4: big.NewInt(100), 6: packed, 8: big.NewInt(0), 9: one,
		11: big.NewInt(230000000000000), 13: big.NewInt(146000000000000), 15: big.NewInt(600),
		17: big.NewInt(3000000), 18: big.NewInt(30000000), 19: big.NewInt(5000000000),
		23: balance, 24: balance, 25: new(big.Int).Mul(balance, big.NewInt(2)), 28: one, 29: one, 30: one, 31: big.NewInt(0), 32: big.NewInt(0), 36: big.NewInt(98),
	}
	if ramp {
		slots[5] = new(big.Int).Or(new(big.Int).Lsh(big.NewInt(200000), 128), big.NewInt(100000000000000))
		slots[7] = big.NewInt(50)
		slots[8] = big.NewInt(200)
	}
	fn := func(method, to, data string) (string, error) {
		switch method {
		case "eth_getCode":
			switch to {
			case pool:
				return "0x" + hex.EncodeToString(code), nil
			case lp:
				return "0x" + hex.EncodeToString(lpCode), nil
			default:
				return "0x" + hex.EncodeToString(tokenCode), nil
			}
		case "eth_getStorageAt":
			var slot uint64
			_, _ = fmt.Sscanf(data, "0x%x", &slot)
			if n, ok := slots[slot]; ok {
				return "0x" + word(n), nil
			}
			return "0x" + word(big.NewInt(0)), nil
		case "eth_call":
			sel := data
			if len(sel) >= 10 {
				sel = sel[:10]
			}
			switch {
			case to == pool && sel == "0xfc0c546a":
				return "0x" + rssAddr(lp), nil
			case to == lp && sel == "0x07546172":
				return "0x" + rssAddr(pool), nil
			case sel == selectorCoins:
				idx := new(big.Int)
				_, _ = idx.SetString(data[10:], 16)
				if idx.Uint64() == 0 {
					return "0x" + rssAddr(token0), nil
				}
				return "0x" + rssAddr(token1), nil
			case sel == selectorDecimalsWeighted:
				return "0x" + word(big.NewInt(18)), nil
			case sel == "0x18160ddd":
				return "0x" + word(balance), nil
			case sel == "0x70a08231":
				return "0x" + word(balance), nil
			default:
				return "0x" + word(big.NewInt(0)), nil
			}
		}
		return "0x", nil
	}
	block := domain.BlockRef{ChainKey: rssChain, Number: 100, Hash: rssBlockHash, TimestampMS: 1767225600000}
	return stateReader{
		name:      "curve-crypto2-" + map[bool]string{false: "full", true: "ramp"}[ramp],
		transport: func() http.RoundTripper { return stateReaderMemRPC{fn: fn} },
		read: func(ctx context.Context, c *rpc.Client) (any, error) {
			a := &Adapter{Client: c, Chain: config.Chain{Key: rssChain}}
			return a.readCurveCrypto(ctx, p, rssAnchor(), block)
		},
		ignored: func(r stateReply, _ stateCorruption) string {
			if r.method == "eth_getCode" {
				return "Curve Crypto runtime/token code is admission hash input at curve_crypto.go:31-80"
			}
			return ""
		},
		verify: func(r stateReply, c stateCorruption, got any) error {
			poolGot := got.(domain.Pool)
			if poolGot.MultiAsset == nil || poolGot.MultiAsset.CurveCrypto == nil {
				return fmt.Errorf("curve crypto state missing")
			}
			if len(c.data) >= 32 {
				want := domain.Amount(new(big.Int).SetBytes(c.data[:32]).String())
				switch {
				case strings.Contains(r.params, `"0x1"`):
					if poolGot.MultiAsset.CurveCrypto.PriceScale != want {
						return fmt.Errorf("curve crypto price scale mismatch got=%s want=%s", poolGot.MultiAsset.CurveCrypto.PriceScale, want)
					}
				case strings.Contains(r.params, `"0x2"`):
					if poolGot.MultiAsset.CurveCrypto.PriceOracle != want {
						return fmt.Errorf("curve crypto price oracle mismatch got=%s want=%s", poolGot.MultiAsset.CurveCrypto.PriceOracle, want)
					}
				case strings.Contains(r.params, `"0x3"`):
					if poolGot.MultiAsset.CurveCrypto.LastPrices != want {
						return fmt.Errorf("curve crypto last prices mismatch got=%s want=%s", poolGot.MultiAsset.CurveCrypto.LastPrices, want)
					}
				case strings.Contains(r.params, `"0x11"`):
					if poolGot.FeeNumerator != new(big.Int).SetBytes(c.data[:32]).Uint64() {
						return fmt.Errorf("curve crypto fee mismatch got=%d want=%s", poolGot.FeeNumerator, want)
					}
				case strings.Contains(r.params, `"0x13"`):
					if poolGot.MultiAsset.AdminFee != new(big.Int).SetBytes(c.data[:32]).Uint64() {
						return fmt.Errorf("curve crypto admin fee mismatch got=%d want=%s", poolGot.MultiAsset.AdminFee, want)
					}
				case strings.Contains(r.params, "0x18160ddd") && poolGot.MultiAsset.CurveCrypto.TotalSupply != want:
					return fmt.Errorf("curve crypto supply mismatch")
				}
			}
			return nil
		},
	}
}

func TestStateReaderCurveCrypto(t *testing.T) {
	t.Parallel()
	runStateReaderAtLeast(t, func() stateReader { return stateReaderCurveCrypto(t, false) }, 600, 400)
	runStateReaderAtLeast(t, func() stateReader { return stateReaderCurveCrypto(t, true) }, 600, 400)
}

func stateReaderCurveNG(t *testing.T) stateReader {
	raw, err := os.ReadFile("../../../test/contracts/curve-ng-runtime-template.json")
	if err != nil {
		t.Fatal(err)
	}
	var fixture struct {
		Template string `json:"runtime_template_hex"`
	}
	if err := json.Unmarshal(raw, &fixture); err != nil {
		t.Fatal(err)
	}
	template, err := hex.DecodeString(fixture.Template)
	if err != nil {
		t.Fatal(err)
	}
	addr := func(i int) string { return fmt.Sprintf("0x%040x", i) }
	word := func(n *big.Int) string { return rssWord(n) }
	pool, token0, token1 := addr(50), addr(1), addr(2)
	const n = 2
	one := new(big.Int).Exp(big.NewInt(10), big.NewInt(18), nil)
	balance := new(big.Int).Exp(big.NewInt(10), big.NewInt(24), nil)
	immutable := make([]byte, curveNGImmutableBytes)
	set := func(offset int, value *big.Int) { value.FillBytes(immutable[offset : offset+32]) }
	for _, offset := range []int{0, 32, 96, 384, 704, 992, 1280, 1568} {
		set(offset, big.NewInt(n))
	}
	set(64, big.NewInt(90))
	set(128, big.NewInt(1))
	set(160, big.NewInt(2))
	set(736, one)
	set(768, one)
	code := append(append([]byte{}, template...), immutable...)
	codeHash := sha256.Sum256(code)
	tokenCode := []byte{0x60, 2, 0x55}
	tokenHash := sha256.Sum256(tokenCode)
	v := &config.MultiAssetConfig{ExpectedCodeSHA256: hex.EncodeToString(codeHash[:]), TokenPolicy: "standard-no-bpt", Tokens: []config.MultiTokenConfig{{Token: token0, ExpectedCodeSHA256: hex.EncodeToString(tokenHash[:])}, {Token: token1, ExpectedCodeSHA256: hex.EncodeToString(tokenHash[:])}}}
	p := config.PoolConfig{ID: pool, Protocol: "curve-stableswap-ng", Token0: token0, Token1: token1, FeeNumerator: 4000000, FeeDenominator: 10000000000, MultiAsset: v}
	pack := func(a, b *big.Int) *big.Int {
		return new(big.Int).Or(new(big.Int).Set(a), new(big.Int).Lsh(new(big.Int).Set(b), 128))
	}
	slots := map[uint64]*big.Int{1: big.NewInt(n), 2: new(big.Int).Add(balance, big.NewInt(100)), 3: new(big.Int).Add(balance, big.NewInt(101)), 16: big.NewInt(n), 25: big.NewInt(n - 1), 34: pack(new(big.Int).Mul(balance, big.NewInt(n)), new(big.Int).Mul(balance, big.NewInt(n))), 37: pack(big.NewInt(90), big.NewInt(90)), 26: pack(one, one)}
	fn := func(method, to, data string) (string, error) {
		switch method {
		case "eth_getCode":
			if to == pool {
				return "0x" + hex.EncodeToString(code), nil
			}
			return "0x" + hex.EncodeToString(tokenCode), nil
		case "eth_getStorageAt":
			var slot uint64
			_, _ = fmt.Sscanf(data, "0x%x", &slot)
			return "0x" + word(slots[slot]), nil
		case "eth_call":
			sel := data
			if len(sel) >= 10 {
				sel = sel[:10]
			}
			switch sel {
			case "0x29357750":
				return "0x" + word(big.NewInt(n)), nil
			case "0xfd0684b1":
				return "0x" + word(big.NewInt(32)) + word(big.NewInt(n)) + word(one) + word(one), nil
			case "0x14f05979":
				return "0x" + word(big.NewInt(32)) + word(big.NewInt(n)) + word(balance) + word(balance), nil
			case selectorCoins:
				idx := new(big.Int)
				_, _ = idx.SetString(data[10:], 16)
				if idx.Uint64() == 0 {
					return "0x" + rssAddr(token0), nil
				}
				return "0x" + rssAddr(token1), nil
			case selectorDecimalsWeighted:
				return "0x" + word(big.NewInt(18)), nil
			case "0xe2e7d264":
				idx := new(big.Int)
				_, _ = idx.SetString(data[10:], 16)
				return "0x" + word(new(big.Int).Add(big.NewInt(100), idx)), nil
			case curveNGSelectorMAExpTime, curveNGSelectorDMaTime:
				return "0x" + word(big.NewInt(600)), nil
			case selectorAPrecise:
				return "0x" + word(big.NewInt(10000)), nil
			case selectorFee:
				return "0x" + word(big.NewInt(4000000)), nil
			case selectorAdminFee:
				return "0x" + word(big.NewInt(5000000000)), nil
			case "0x8edfdd5f":
				return "0x" + word(big.NewInt(20000000000)), nil
			default:
				return "0x" + word(big.NewInt(0)), nil
			}
		}
		return "0x", nil
	}
	block := domain.BlockRef{ChainKey: rssChain, Number: 100, Hash: rssBlockHash, TimestampMS: 1767225600000}
	return stateReader{
		name:      "curve-ng",
		transport: func() http.RoundTripper { return stateReaderMemRPC{fn: fn} },
		read: func(ctx context.Context, c *rpc.Client) (any, error) {
			a := &Adapter{Client: c, Chain: config.Chain{Key: rssChain}}
			return a.readCurveNG(ctx, p, rssAnchor(), block)
		},
		ignored: func(r stateReply, _ stateCorruption) string {
			if r.method == "eth_getCode" {
				return "Curve NG runtime/token code is admission hash input at curve_ng.go:25-180"
			}
			return ""
		},
		verify: func(r stateReply, c stateCorruption, got any) error {
			poolGot := got.(domain.Pool)
			if poolGot.MultiAsset == nil || poolGot.MultiAsset.CurveNG == nil || len(poolGot.MultiAsset.Assets) != n {
				return fmt.Errorf("curve NG state missing")
			}
			if strings.Contains(r.params, "0xfd0684b1") && c.word >= 2 && c.word <= 3 && len(c.data) >= (c.word+1)*32 {
				want := domain.Amount(new(big.Int).SetBytes(c.data[c.word*32 : (c.word+1)*32]).String())
				if poolGot.MultiAsset.Assets[c.word-2].Scaling != want {
					return fmt.Errorf("curve NG rate mismatch")
				}
			}
			if strings.Contains(r.params, "0x14f05979") && c.word >= 2 && c.word <= 3 && len(c.data) >= (c.word+1)*32 {
				want := domain.Amount(new(big.Int).SetBytes(c.data[c.word*32 : (c.word+1)*32]).String())
				if poolGot.MultiAsset.Assets[c.word-2].Balance != want {
					return fmt.Errorf("curve NG balance mismatch")
				}
			}
			if len(c.data) >= 32 && strings.Contains(r.params, selectorAPrecise) {
				want := domain.Amount(new(big.Int).SetBytes(c.data[:32]).String())
				if poolGot.MultiAsset.Amplification != want {
					return fmt.Errorf("curve NG amplification mismatch got=%s want=%s", poolGot.MultiAsset.Amplification, want)
				}
			}
			if len(c.data) >= 32 && strings.Contains(r.params, selectorFee) {
				want := new(big.Int).SetBytes(c.data[:32]).Uint64()
				if poolGot.FeeNumerator != want {
					return fmt.Errorf("curve NG fee mismatch got=%d want=%d", poolGot.FeeNumerator, want)
				}
			}
			return nil
		},
	}
}

func TestStateReaderCurveNG(t *testing.T) {
	t.Parallel()
	runStateReaderAtLeast(t, func() stateReader { return stateReaderCurveNG(t) }, 600, 400)
}

func stateReaderCurveOrdinary(t *testing.T) stateReader {
	addr := func(i int) string { return fmt.Sprintf("0x%040x", i) }
	pool, token0, token1 := addr(50), addr(1), addr(2)
	code := []byte{0x60, 1, 0x60, 0, 0x55}
	digest := sha256.Sum256(code)
	stable := &config.StablePoolConfig{ExpectedCodeSHA256: hex.EncodeToString(digest[:])}
	p := config.PoolConfig{ID: pool, Protocol: "curve-plain2-basic", Token0: token0, Token1: token1, FeeNumerator: 4000000, FeeDenominator: 10000000000, Stable: stable}
	balances := []*big.Int{big.NewInt(123456789), big.NewInt(987654321)}
	fn := func(method, to, data string) (string, error) {
		word := func(n *big.Int) string { return rssWord(n) }
		switch method {
		case "eth_getCode":
			return "0x" + hex.EncodeToString(code), nil
		case "eth_getStorageAt":
			return "0x" + word(new(big.Int).Exp(big.NewInt(10), big.NewInt(18), nil)), nil
		case "eth_call":
			sel := data
			if len(sel) >= 10 {
				sel = sel[:10]
			}
			switch sel {
			case selectorCoins:
				if data[len(data)-1] == '0' {
					return "0x" + rssAddr(token0), nil
				}
				return "0x" + rssAddr(token1), nil
			case selectorBalances:
				if data[len(data)-1] == '0' {
					return "0x" + word(balances[0]), nil
				}
				return "0x" + word(balances[1]), nil
			case selectorFee:
				return "0x" + word(big.NewInt(4000000)), nil
			case selectorAPrecise:
				return "0x" + word(big.NewInt(12300)), nil
			case selectorAdminFee:
				return "0x" + word(big.NewInt(5000000000)), nil
			default:
				return "0x" + word(big.NewInt(0)), nil
			}
		}
		return "0x", nil
	}
	return stateReader{
		name:      "curve-ordinary",
		transport: func() http.RoundTripper { return stateReaderMemRPC{fn: fn} },
		read: func(ctx context.Context, c *rpc.Client) (any, error) {
			a := &Adapter{Client: c, Chain: config.Chain{Key: rssChain}}
			return a.readStable(ctx, p, rssAnchor())
		},
		ignored: func(r stateReply, _ stateCorruption) string {
			if r.method == "eth_getCode" {
				return "Curve ordinary runtime code is an admission hash at stable.go:55-75"
			}
			return ""
		},
		verify: func(r stateReply, c stateCorruption, got any) error {
			poolGot := got.(domain.Pool)
			if poolGot.Stable == nil {
				return fmt.Errorf("curve ordinary state missing")
			}
			if strings.Contains(r.params, selectorBalances) && len(c.data) >= 32 {
				want := domain.Amount(new(big.Int).SetBytes(c.data[:32]).String())
				if strings.Contains(r.params, selectorBalances+fmt.Sprintf("%064x", 0)) && poolGot.Reserve0 != want ||
					strings.Contains(r.params, selectorBalances+fmt.Sprintf("%064x", 1)) && poolGot.Reserve1 != want {
					return fmt.Errorf("curve ordinary balance mismatch")
				}
			}
			if strings.Contains(r.params, selectorAPrecise) && poolGot.Stable.Amplification != domain.Amount(new(big.Int).SetBytes(c.data[:32]).String()) {
				return fmt.Errorf("curve ordinary amp mismatch")
			}
			if strings.Contains(r.params, selectorFee) && poolGot.FeeNumerator != new(big.Int).SetBytes(c.data[:32]).Uint64() {
				return fmt.Errorf("curve ordinary fee mismatch")
			}
			if len(c.data) >= 32 && strings.Contains(r.params, `"0xb"`) {
				want := domain.Amount(new(big.Int).SetBytes(c.data[:32]).String())
				if poolGot.Stable.Rate0 != want {
					return fmt.Errorf("curve ordinary rate0 mismatch got=%s want=%s", poolGot.Stable.Rate0, want)
				}
			}
			if len(c.data) >= 32 && strings.Contains(r.params, `"0xc"`) {
				want := domain.Amount(new(big.Int).SetBytes(c.data[:32]).String())
				if poolGot.Stable.Rate1 != want {
					return fmt.Errorf("curve ordinary rate1 mismatch got=%s want=%s", poolGot.Stable.Rate1, want)
				}
			}
			return nil
		},
	}
}

func TestStateReaderCurveOrdinary(t *testing.T) {
	t.Parallel()
	runStateReaderAtLeast(t, func() stateReader { return stateReaderCurveOrdinary(t) }, 600, 400)
}

func stateReaderCurveMeta(t *testing.T) stateReader {
	var fixture struct {
		Cases []struct {
			Name   string            `json:"name"`
			Pool   domain.Pool       `json:"pool"`
			Config config.PoolConfig `json:"config"`
		} `json:"cases"`
	}
	raw, err := os.ReadFile("../../../test/contracts/curve-meta-service.json")
	if err != nil {
		t.Fatal(err)
	}
	if err := json.Unmarshal(raw, &fixture); err != nil || len(fixture.Cases) == 0 {
		t.Fatalf("curve meta fixture: %v", err)
	}
	case0 := fixture.Cases[0]
	var runtimes map[string]struct {
		Implementation string
		Clone          string
		Token0         string
		Token1         string
		Base           string
	}
	raw, err = os.ReadFile("../../../test/contracts/curve-meta-runtime.json")
	if err != nil {
		t.Fatal(err)
	}
	if err := json.Unmarshal(raw, &runtimes); err != nil {
		t.Fatal(err)
	}
	code, ok := runtimes[case0.Name]
	if !ok {
		t.Fatalf("missing curve meta runtime %s", case0.Name)
	}
	node := rssNewRPC(t)
	decodeRuntime := func(s string) []byte {
		b, err := hex.DecodeString(strings.TrimPrefix(s, "0x"))
		if err != nil {
			t.Fatal(err)
		}
		return b
	}
	node.code(case0.Config.ID, decodeRuntime(code.Clone))
	node.code(case0.Config.MultiAsset.ExpectedImplementation, decodeRuntime(code.Implementation))
	node.code(domain.CurveMetaBasePool, decodeRuntime(code.Base))
	node.code(case0.Config.Token0, decodeRuntime(code.Token0))
	node.code(case0.Config.Token1, decodeRuntime(code.Token1))
	m := case0.Pool.MultiAsset.CurveMeta
	if m == nil {
		t.Fatal("curve meta fixture has no state")
	}
	amountWord := func(v domain.Amount) string {
		n, ok := new(big.Int).SetString(string(v), 10)
		if !ok {
			t.Fatalf("invalid amount %q", v)
		}
		return rssWord(n)
	}
	callAmount := func(to, data string, v domain.Amount) {
		node.call(to, "", "", "")
		delete(node.results, rssKey{method: "eth_call", to: to, data: ""})
		node.results[rssKey{method: "eth_call", to: to, data: data}] = "0x" + amountWord(v)
	}
	// Populate the exact scalar calls used by readCurveMeta.
	callAmount(domain.CurveMetaBasePool, "0xbb7b8b80", m.BaseVirtualPrice)
	for i, token := range []string{case0.Config.Token0, case0.Config.Token1} {
		node.results[rssKey{method: "eth_call", to: case0.Config.ID, data: selectorCoins + fmt.Sprintf("%064x", i)}] = "0x" + rssAddr(token)
		decimals := int64(18)
		if i == 0 {
			decimals = 0
		}
		node.results[rssKey{method: "eth_call", to: token, data: selectorDecimalsWeighted}] = "0x" + rssWord(big.NewInt(decimals))
		bal := m.StoredBalances[i]
		if i == 0 {
			bal = case0.Pool.MultiAsset.Assets[i].Balance
		}
		node.results[rssKey{method: "eth_call", to: case0.Config.ID, data: selectorBalances + fmt.Sprintf("%064x", i)}] = "0x" + amountWord(case0.Pool.MultiAsset.Assets[i].Balance)
		node.results[rssKey{method: "eth_call", to: token, data: "0x70a08231" + rssAddr(case0.Config.ID)}] = "0x" + amountWord(m.StoredBalances[i])
		node.results[rssKey{method: "eth_call", to: case0.Config.ID, data: "0xe2e7d264" + fmt.Sprintf("%064x", i)}] = "0x" + amountWord(m.AdminBalances[i])
		_ = bal
	}
	node.results[rssKey{method: "eth_call", to: case0.Config.ID, data: selectorAPrecise}] = "0x" + rssWord(new(big.Int).SetUint64(12300))
	node.results[rssKey{method: "eth_call", to: case0.Config.ID, data: selectorFee}] = "0x" + rssWord(new(big.Int).SetUint64(4000000))
	node.results[rssKey{method: "eth_call", to: case0.Config.ID, data: selectorAdminFee}] = "0x" + rssWord(new(big.Int).SetUint64(5000000000))
	rate := case0.Pool.MultiAsset.Assets[0].Scaling
	node.results[rssKey{method: "eth_getStorageAt", to: case0.Config.ID, data: "0xb"}] = "0x" + amountWord(rate)
	block := domain.BlockRef{ChainKey: case0.Pool.ChainKey, Number: m.BlockNumber, Hash: m.BlockHash, TimestampMS: m.Timestamp * 1000}
	return stateReader{
		name: "curve-meta",
		transport: func() http.RoundTripper {
			clone := rssNewRPC(t)
			clone.results = make(map[rssKey]string, len(node.results))
			for k, v := range node.results {
				clone.results[k] = v
			}
			return &stateReaderRSSRPC{base: clone}
		},
		read: func(ctx context.Context, c *rpc.Client) (any, error) {
			a := &Adapter{Client: c, Chain: config.Chain{Key: block.ChainKey}}
			return a.readCurveMeta(ctx, case0.Config, map[string]any{"blockHash": block.Hash, "requireCanonical": true}, block)
		},
		verify: func(r stateReply, c stateCorruption, got any) error {
			p := got.(domain.Pool)
			if p.MultiAsset == nil || p.MultiAsset.CurveMeta == nil || len(p.MultiAsset.Assets) != 2 {
				return fmt.Errorf("curve meta state incomplete %#v", p.MultiAsset)
			}
			if strings.Contains(r.params, selectorAPrecise) {
				want := new(big.Int).SetBytes(c.data[:32]).Uint64()
				if p.MultiAsset.Amplification != domain.Amount(fmt.Sprint(want)) {
					return fmt.Errorf("curve meta amp mismatch")
				}
			}
			if strings.Contains(r.params, selectorFee) {
				want := new(big.Int).SetBytes(c.data[:32]).Uint64()
				if p.FeeNumerator != want {
					return fmt.Errorf("curve meta fee mismatch")
				}
			}
			if strings.Contains(r.params, "0xbb7b8b80") {
				want := domain.Amount(new(big.Int).SetBytes(c.data[:32]).String())
				if p.MultiAsset.CurveMeta.BaseVirtualPrice != want {
					return fmt.Errorf("curve meta base virtual price mismatch got=%s want=%s", p.MultiAsset.CurveMeta.BaseVirtualPrice, want)
				}
			}
			return nil
		},
	}
}

func TestStateReaderCurveMeta(t *testing.T) {
	t.Parallel()
	// The pinned implementation bytecode is deliberately long and contributes
	// most of the independent mutations. Keep the limit above the complete
	// request set so scalar fee, A, and base virtual-price words are exercised.
	// Keep the limit above the complete request set so scalar fee, A, and base
	// virtual-price words are exercised alongside the long implementation code.
	runStateReaderAtLeast(t, func() stateReader { return stateReaderCurveMeta(t) }, 4000, 400)
}
