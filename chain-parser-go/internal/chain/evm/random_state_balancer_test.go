package evm

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"golang.org/x/crypto/sha3"
	"io"
	"math"
	"math/big"
	"math/rand"
	"net/http"
	"os"
	"reflect"
	"strings"
	"sync"
	"testing"
	"time"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

func rsvAddress(i int) string { return fmt.Sprintf("0x%040x", i) }
func rsvRootError(err error) string {
	for {
		next := errors.Unwrap(err)
		if next == nil {
			return err.Error()
		}
		err = next
	}
}
func rsvBalWord(v *big.Int) string { return fmt.Sprintf("%064x", v) }
func rsvBalSelector(sig string) string {
	h := sha3.NewLegacyKeccak256()
	_, _ = h.Write([]byte(sig))
	return "0x" + hex.EncodeToString(h.Sum(nil)[:4])
}

var (
	rsvBalSelectorGetVault      = rsvBalSelector("getVault()")
	rsvBalSelectorGetPoolID     = rsvBalSelector("getPoolId()")
	rsvBalSelectorGetPool       = rsvBalSelector("getPool(bytes32)")
	rsvBalSelectorPausedState   = rsvBalSelector("getPausedState()")
	rsvBalSelectorWeights       = rsvBalSelector("getNormalizedWeights()")
	rsvBalSelectorScaling       = rsvBalSelector("getScalingFactors()")
	rsvBalSelectorPoolTokens    = rsvBalSelector("getPoolTokens(bytes32)")
	rsvBalSelectorTokenInfo     = rsvBalSelector("getPoolTokenInfo(bytes32,address)")
	rsvBalSelectorSwapFee       = rsvBalSelector("getSwapFeePercentage()")
	rsvBalSelectorDecimals      = rsvBalSelector("decimals()")
	rsvBalSelectorAmplification = rsvBalSelector("getAmplificationParameter()")
)

type rsvBalModel struct {
	pool, vault               string
	tokens                    [3]string
	poolCode                  []byte
	tokenCode                 [3][]byte
	poolID                    string
	weights                   [3]*big.Int
	balances                  [3]*big.Int
	scales                    [3]*big.Int
	decimals                  [3]*big.Int
	last                      *big.Int
	fee                       *big.Int
	swapBalances, swapWeights bool
	bad                       int
	anchor                    map[string]any
}
type rsvBalRT struct {
	t *testing.T
	m *rsvBalModel
}

func (r rsvBalRT) RoundTrip(req *http.Request) (*http.Response, error) {
	body, _ := io.ReadAll(req.Body)
	var q struct {
		ID     json.RawMessage   `json:"id"`
		Method string            `json:"method"`
		Params []json.RawMessage `json:"params"`
	}
	_ = json.Unmarshal(body, &q)
	var a map[string]any
	_ = json.Unmarshal(q.Params[len(q.Params)-1], &a)
	if !reflect.DeepEqual(a, r.m.anchor) {
		r.t.Fatalf("bal anchor")
	}
	word := func(v *big.Int) string { return rsvBalWord(v) }
	aw := func(s string) string { return strings.Repeat("0", 24) + s[2:] }
	out := "0x"
	switch q.Method {
	case "eth_getCode":
		var to string
		_ = json.Unmarshal(q.Params[0], &to)
		var code []byte
		switch to {
		case r.m.pool, r.m.vault:
			code = r.m.poolCode
		case r.m.tokens[0]:
			code = r.m.tokenCode[0]
		case r.m.tokens[1]:
			code = r.m.tokenCode[1]
		case r.m.tokens[2]:
			code = r.m.tokenCode[2]
		default:
			r.t.Fatalf("unexpected bal code address %s", to)
		}
		if r.m.bad == 2 {
			code = []byte{0x60, 0x01}
		}
		out = "0x" + hex.EncodeToString(code)
	case "eth_call":
		var c map[string]string
		_ = json.Unmarshal(q.Params[0], &c)
		d := c["data"]
		sel := d[:10]
		switch sel {
		case rsvBalSelectorGetVault:
			out = "0x" + aw(r.m.vault)
		case rsvBalSelectorGetPoolID:
			out = r.m.poolID
			if r.m.bad == 2 {
				out = "0x" + strings.Repeat("1", 64)
			}
		case rsvBalSelectorGetPool:
			spec := big.NewInt(1)
			if r.m.bad == 3 || r.m.bad == 5 {
				spec = big.NewInt(2)
			}
			out = "0x" + aw(r.m.pool) + word(spec)
			if r.m.bad == 3 {
				out = "0x" + aw(rsvAddress(99)) + word(big.NewInt(1))
			}
		case rsvBalSelectorPausedState:
			paused := big.NewInt(0)
			if r.m.bad == 4 {
				paused = big.NewInt(1)
			}
			out = "0x" + word(paused) + word(big.NewInt(0)) + word(big.NewInt(0))
		case rsvBalSelectorWeights:
			w0, w1, w2 := r.m.weights[0], r.m.weights[1], r.m.weights[2]
			if r.m.swapWeights {
				w0, w1 = w1, w0
			}
			if r.m.bad == 3 {
				w2 = new(big.Int).Sub(w2, big.NewInt(1))
			}
			out = "0x" + word(big.NewInt(32)) + word(big.NewInt(3)) + word(w0) + word(w1) + word(w2)
		case rsvBalSelectorScaling:
			out = "0x" + word(big.NewInt(32)) + word(big.NewInt(3)) + word(r.m.scales[0]) + word(r.m.scales[1]) + word(r.m.scales[2])
		case rsvBalSelectorDecimals:
			i := 0
			for j, token := range r.m.tokens {
				if c["to"] == token {
					i = j
				}
			}
			out = "0x" + word(r.m.decimals[i])
		case rsvBalSelectorPoolTokens:
			b0, b1, b2 := r.m.balances[0], r.m.balances[1], r.m.balances[2]
			if r.m.swapBalances {
				b0, b1 = b1, b0
			}
			out = "0x" + word(big.NewInt(96)) + word(big.NewInt(224)) + word(r.m.last) + word(big.NewInt(3)) + "" + aw(r.m.tokens[0]) + aw(r.m.tokens[1]) + aw(r.m.tokens[2]) + word(big.NewInt(3)) + word(b0) + word(b1) + word(b2)
		case rsvBalSelectorTokenInfo:
			var i int
			for j := range r.m.tokens {
				if strings.HasSuffix(d, r.m.tokens[j][2:]) {
					i = j
				}
			}
			out = "0x" + word(r.m.balances[i]) + word(big.NewInt(0)) + word(r.m.last) + word(big.NewInt(0))
		case rsvBalSelectorSwapFee:
			out = "0x" + word(r.m.fee)
		default:
			r.t.Fatalf("bal selector %s", sel)
		}
	default:
		r.t.Fatalf("unexpected bal rpc method %s", q.Method)
	}
	if r.m.bad == 1 && q.Method == "eth_call" && strings.HasPrefix(out, "0x") && len(out) > 10 {
		out = out[:len(out)-2]
	}
	if r.m.bad == 2 && q.Method == "eth_call" && rsvSelFromJSON(q.Params[0]) == rsvBalSelectorPoolTokens {
		out = "0x01"
	}
	b, _ := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": json.RawMessage(q.ID), "result": out})
	return &http.Response{StatusCode: 200, Header: make(http.Header), Body: io.NopCloser(bytes.NewReader(b))}, nil
}
func rsvSelFromJSON(raw json.RawMessage) string {
	var c map[string]string
	_ = json.Unmarshal(raw, &c)
	if len(c["data"]) < 10 {
		return ""
	}
	return c["data"][:10]
}
func rsvUint112(r *rand.Rand) *big.Int {
	v := new(big.Int).SetUint64(r.Uint64())
	v.Lsh(v, 48)
	v.Or(v, new(big.Int).SetUint64(r.Uint64()&((uint64(1)<<48)-1)))
	return v
}
func rsvBalFixture(r *rand.Rand) *rsvBalModel {
	m := &rsvBalModel{pool: rsvAddress(3), vault: rsvAddress(5), tokens: [3]string{rsvAddress(1), rsvAddress(2), rsvAddress(4)}, poolCode: []byte{0x60, 1, 0x55}, fee: big.NewInt(1000000000000000), anchor: map[string]any{"blockHash": "0x" + strings.Repeat("d", 64), "requireCanonical": true}}
	m.poolID = m.pool + "0001" + strings.Repeat("0", 20)
	for i := 0; i < 3; i++ {
		m.tokenCode[i] = []byte{0x60, byte(2 + i), 0x55}
		m.balances[i] = rsvUint112(r)
		for j := 0; j < i; j++ {
			if m.balances[i].Cmp(m.balances[j]) == 0 {
				m.balances[i].Add(m.balances[i], big.NewInt(1))
			}
		}
		if i == 0 {
			m.weights[i] = new(big.Int).SetUint64(100000000000000000 + r.Uint64()%200000000000000001)
		} else if i == 1 {
			m.weights[i] = new(big.Int).SetUint64(200000000000000000 + r.Uint64()%200000000000000001)
		} else {
			m.weights[i] = new(big.Int).Sub(big.NewInt(1000000000000000000), new(big.Int).Add(m.weights[0], m.weights[1]))
		}
		m.decimals[i] = new(big.Int).SetUint64(uint64((i + int(r.Uint64()%19)) % 19))
		m.scales[i] = new(big.Int).Exp(big.NewInt(10), new(big.Int).Sub(big.NewInt(36), m.decimals[i]), nil)
	}
	m.last = new(big.Int).SetUint64(uint64(r.Uint64() & math.MaxUint32))
	m.fee = new(big.Int).SetUint64(r.Uint64() % 100000000000000001)
	return m
}
func rsvBalAdapter(t *testing.T, m *rsvBalModel) *Adapter {
	c := rpc.New([]string{"memory://rsv-bal"}, time.Second, 1<<20)
	c.HTTP.Transport = rsvBalRT{t: t, m: m}
	return &Adapter{Client: c, Chain: config.Chain{Key: "evm:31337"}}
}
func rsvBalConfig(m *rsvBalModel) config.PoolConfig {
	ph := sha256.Sum256(m.poolCode)
	th := func(i int) string { h := sha256.Sum256(m.tokenCode[i]); return hex.EncodeToString(h[:]) }
	poolHash := hex.EncodeToString(ph[:])
	ts := []config.MultiTokenConfig{{Token: m.tokens[0], ExpectedCodeSHA256: th(0)}, {Token: m.tokens[1], ExpectedCodeSHA256: th(1)}, {Token: m.tokens[2], ExpectedCodeSHA256: th(2)}}
	return config.PoolConfig{ID: m.pool, Protocol: "balancer-v2-weighted-multi", Token0: m.tokens[0], Token1: m.tokens[1], FeeNumerator: m.fee.Uint64(), FeeDenominator: 1000000000000000000, MultiAsset: &config.MultiAssetConfig{ExpectedCodeSHA256: poolHash, ExpectedVault: m.vault, ExpectedVaultCodeSHA256: poolHash, PoolID: m.poolID, TokenPolicy: "standard-no-bpt", Tokens: ts}}
}
func rsvBalExpected(m *rsvBalModel, block domain.BlockRef) domain.Pool {
	ph := sha256.Sum256(m.poolCode)
	hs := hex.EncodeToString(ph[:])
	assets := make([]domain.MultiAsset, 3)
	weights := make([]domain.Amount, 3)
	for i := range assets {
		h := sha256.Sum256(m.tokenCode[i])
		assets[i] = domain.MultiAsset{Token: m.tokens[i], Balance: domain.Amount(m.balances[i].String()), Scaling: domain.Amount(m.scales[i].String()), CodeSHA256: hex.EncodeToString(h[:])}
		weights[i] = domain.Amount(m.weights[i].String())
	}
	ma := &domain.MultiAssetState{CodeSHA256: hs, Vault: m.vault, VaultCodeSHA256: hs, PoolID: m.poolID, Assets: assets, Weights: weights, Amplification: "0"}
	return domain.Pool{ChainKey: "evm:31337", PoolID: m.pool, Protocol: "balancer-v2-weighted-multi", Token0: m.tokens[0], Token1: m.tokens[1], Reserve0: domain.Amount(m.balances[0].String()), Reserve1: domain.Amount(m.balances[1].String()), FeeNumerator: m.fee.Uint64(), FeeDenominator: 1000000000000000000, AdapterVersion: "balancer-v2-weighted-multi/static-1", TokenBehavior: "standard", MultiAsset: ma}
}

func TestRandomStateBalancerWeighted(t *testing.T) {
	rr := rand.New(rand.NewSource(0xacedc0de))
	coverage := [3][3]int{}
	weightCoverage := [2]int{}
	for i := 0; i < 200; i++ {
		m := rsvBalFixture(rr)
		if i < 5 {
			m.weights[0] = big.NewInt(10000000000000000)
			m.weights[1] = big.NewInt(10000000000000000)
			m.weights[2] = big.NewInt(980000000000000000)
		}
		if i >= 5 && i < 10 {
			m.weights[0] = big.NewInt(980000000000000000)
			m.weights[1] = big.NewInt(10000000000000000)
			m.weights[2] = big.NewInt(10000000000000000)
		}
		if m.weights[0].Cmp(big.NewInt(10000000000000000)) == 0 {
			weightCoverage[0]++
		}
		if m.weights[0].Cmp(big.NewInt(980000000000000000)) == 0 {
			weightCoverage[1]++
		}
		for j := range m.balances {
			if i >= j*5 && i < j*5+5 {
				m.balances[j] = big.NewInt(0)
			}
			if i >= 15+j*5 && i < 20+j*5 {
				m.balances[j] = big.NewInt(1)
			}
			if i >= 30+j*5 && i < 35+j*5 {
				m.balances[j] = new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 112), big.NewInt(1))
			}
			if m.balances[j].Sign() == 0 {
				coverage[j][0]++
			}
			if m.balances[j].Cmp(big.NewInt(1)) == 0 {
				coverage[j][1]++
			}
			if m.balances[j].BitLen() == 112 {
				coverage[j][2]++
			}
		}
		block := domain.BlockRef{Number: math.MaxUint32, Hash: m.anchor["blockHash"].(string), TimestampMS: 100000}
		got, e := rsvBalAdapter(t, m).readMultiAsset(context.Background(), rsvBalConfig(m), m.anchor, block)
		if e != nil {
			t.Fatalf("bal valid %d: %v", i, e)
		}
		want := rsvBalExpected(m, block)
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("bal mismatch %d\n got=%#v\nwant=%#v", i, got, want)
		}
	}
	for j, c := range coverage {
		if c[0] < 5 || c[1] < 5 || c[2] < 5 {
			t.Fatalf("weighted balance[%d] boundary coverage=%v", j, c)
		}
	}
	if weightCoverage[0] < 5 || weightCoverage[1] < 5 {
		t.Fatalf("weighted weight boundary coverage=%v", weightCoverage)
	}
}
func TestRandomStateBalancerWeightedInvalid(t *testing.T) {
	want := []string{"STABLE_ABI_SIZE", "STABLE_CODE_HASH_MISMATCH", "MULTI_ASSET_RPC_STATE", "MULTI_ASSET_RPC_STATE", "MULTI_ASSET_RPC_STATE"}
	for i := 0; i < 60; i++ {
		m := rsvBalFixture(rand.New(rand.NewSource(int64(11000 + i))))
		m.bad = i%5 + 1
		if _, e := rsvBalAdapter(t, m).readMultiAsset(context.Background(), rsvBalConfig(m), m.anchor, domain.BlockRef{Number: math.MaxUint32, Hash: m.anchor["blockHash"].(string), TimestampMS: 100000}); e == nil || rsvRootError(e) != want[i%5] {
			t.Fatalf("bal invalid admitted %d", i)
		}
	}
}
func TestRandomStateBalancerWeightedMutationGuards(t *testing.T) {
	for name, mutate := range map[string]func(*rsvBalModel){
		"balance-order": func(m *rsvBalModel) { m.swapBalances = true },
		"weight-index":  func(m *rsvBalModel) { m.swapWeights = true },
	} {
		m := rsvBalFixture(rand.New(rand.NewSource(0xabc000 + int64(len(name)))))
		mutate(m)
		block := domain.BlockRef{Number: math.MaxUint32, Hash: m.anchor["blockHash"].(string), TimestampMS: 100000}
		got, err := rsvBalAdapter(t, m).readMultiAsset(context.Background(), rsvBalConfig(m), m.anchor, block)
		if err == nil && reflect.DeepEqual(got, rsvBalExpected(m, block)) {
			t.Fatalf("mutation %s was not observable", name)
		}
	}
}
func TestRandomStateBalancerWeightedOverflow(t *testing.T) {
	for i := 0; i < 10; i++ {
		m := rsvBalFixture(rand.New(rand.NewSource(int64(0xb000 + i))))
		m.balances[0] = new(big.Int).Lsh(big.NewInt(1), 112)
		_, err := rsvBalAdapter(t, m).readMultiAsset(context.Background(), rsvBalConfig(m), m.anchor, domain.BlockRef{Number: math.MaxUint32, Hash: m.anchor["blockHash"].(string), TimestampMS: 100000})
		if err == nil || rsvRootError(err) != "MULTI_ASSET_RPC_STATE" {
			t.Fatalf("weighted overflow %d error=%v", i, err)
		}
	}
}

type rsvBalStableModel struct {
	pool, vault               string
	tokens                    [2]string
	code                      []byte
	poolID                    string
	balances                  [2]*big.Int
	scales                    [2]*big.Int
	amp, fee                  *big.Int
	isUpdating                bool
	swapBalances, swapScaling bool
	bad                       int
	anchor                    map[string]any
}
type rsvBalStableRT struct {
	t *testing.T
	m *rsvBalStableModel
}

func (r rsvBalStableRT) RoundTrip(req *http.Request) (*http.Response, error) {
	body, _ := io.ReadAll(req.Body)
	var q struct {
		ID     json.RawMessage   `json:"id"`
		Method string            `json:"method"`
		Params []json.RawMessage `json:"params"`
	}
	_ = json.Unmarshal(body, &q)
	var a map[string]any
	_ = json.Unmarshal(q.Params[len(q.Params)-1], &a)
	if !reflect.DeepEqual(a, r.m.anchor) {
		r.t.Fatalf("bal stable anchor")
	}
	w := func(v *big.Int) string { return rsvBalWord(v) }
	aw := func(s string) string { return strings.Repeat("0", 24) + s[2:] }
	out := "0x"
	switch q.Method {
	case "eth_getCode":
		var to string
		_ = json.Unmarshal(q.Params[0], &to)
		if to != r.m.pool && to != r.m.vault {
			r.t.Fatalf("unexpected bal stable code address %s", to)
		}
		out = "0x" + hex.EncodeToString(r.m.code)
	case "eth_call":
		var c map[string]string
		_ = json.Unmarshal(q.Params[0], &c)
		d := c["data"]
		sel := d[:10]
		switch sel {
		case rsvBalSelectorGetVault:
			out = "0x" + aw(r.m.vault)
		case rsvBalSelectorGetPoolID:
			out = r.m.poolID
			if r.m.bad == 2 {
				out = "0x" + strings.Repeat("1", 64)
			}
		case rsvBalSelectorGetPool:
			out = "0x" + aw(r.m.pool) + w(big.NewInt(1))
			if r.m.bad == 3 {
				out = "0x" + aw(rsvAddress(99)) + w(big.NewInt(1))
			}
		case rsvBalSelectorPausedState:
			paused := big.NewInt(0)
			if r.m.bad == 4 {
				paused = big.NewInt(1)
			}
			out = "0x" + w(paused) + w(big.NewInt(0)) + w(big.NewInt(0))
		case rsvBalSelectorAmplification:
			precision := big.NewInt(1000)
			if r.m.bad == 5 {
				precision = big.NewInt(999)
			}
			updating := big.NewInt(0)
			if r.m.isUpdating {
				updating.SetInt64(1)
			}
			out = "0x" + w(r.m.amp) + w(updating) + w(precision)
		case rsvBalSelectorScaling:
			s0, s1 := r.m.scales[0], r.m.scales[1]
			if r.m.swapScaling {
				s0, s1 = s1, s0
			}
			out = "0x" + w(big.NewInt(32)) + w(big.NewInt(2)) + w(s0) + w(s1)
		case rsvBalSelectorPoolTokens:
			b0, b1 := r.m.balances[0], r.m.balances[1]
			if r.m.swapBalances {
				b0, b1 = b1, b0
			}
			out = "0x" + w(big.NewInt(96)) + w(big.NewInt(192)) + w(big.NewInt(0)) + w(big.NewInt(2)) + aw(r.m.tokens[0]) + aw(r.m.tokens[1]) + w(big.NewInt(2)) + w(b0) + w(b1)
		case rsvBalSelectorSwapFee:
			out = "0x" + w(r.m.fee)
		case rsvBalSelectorDecimals:
			out = "0x" + w(big.NewInt(18))
		default:
			r.t.Fatalf("bal stable selector %s", sel)
		}
	default:
		r.t.Fatalf("unexpected bal stable rpc method %s", q.Method)
	}
	if r.m.bad == 1 && q.Method == "eth_call" {
		out = "0x01"
	}
	b, _ := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": json.RawMessage(q.ID), "result": out})
	return &http.Response{StatusCode: 200, Header: make(http.Header), Body: io.NopCloser(bytes.NewReader(b))}, nil
}
func rsvBalStableFixture(r *rand.Rand) *rsvBalStableModel {
	m := &rsvBalStableModel{pool: rsvAddress(13), vault: rsvAddress(15), tokens: [2]string{rsvAddress(11), rsvAddress(12)}, code: []byte{0x60, 1, 0x55}, poolID: "0x" + strings.Repeat("2", 64), anchor: map[string]any{"blockHash": "0x" + strings.Repeat("e", 64), "requireCanonical": true}}
	for i := range m.balances {
		choices := []*big.Int{big.NewInt(0), big.NewInt(1), new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 112), big.NewInt(1))}
		m.balances[i] = choices[r.Intn(len(choices))]
		if r.Intn(3) == 0 {
			m.balances[i] = new(big.Int).SetUint64(r.Uint64() & ((uint64(1) << 60) - 1))
		}
		m.scales[i] = new(big.Int).Exp(big.NewInt(10), big.NewInt(int64(18+r.Intn(19))), nil)
	}
	if m.scales[0].Cmp(m.scales[1]) == 0 {
		exp := int64(19)
		if m.scales[0].Cmp(new(big.Int).Exp(big.NewInt(10), big.NewInt(36), nil)) == 0 {
			exp = 35
		}
		m.scales[1] = new(big.Int).Exp(big.NewInt(10), big.NewInt(exp), nil)
	}
	m.amp = new(big.Int).SetUint64(uint64(1000 + r.Intn(4999001)))
	m.fee = new(big.Int).SetUint64(1000000000000 + r.Uint64()%99999000000000000)
	return m
}
func rsvBalStableAdapter(t *testing.T, m *rsvBalStableModel) *Adapter {
	c := rpc.New([]string{"memory://rsv-bal-stable"}, time.Second, 1<<20)
	c.HTTP.Transport = rsvBalStableRT{t: t, m: m}
	return &Adapter{Client: c, Chain: config.Chain{Key: "evm:31337"}}
}
func rsvBalStableConfig(m *rsvBalStableModel) config.PoolConfig {
	h := sha256.Sum256(m.code)
	d := hex.EncodeToString(h[:])
	return config.PoolConfig{ID: m.pool, Protocol: "balancer-v2-stable2", Token0: m.tokens[0], Token1: m.tokens[1], FeeNumerator: m.fee.Uint64(), FeeDenominator: 1000000000000000000, Stable: &config.StablePoolConfig{ExpectedCodeSHA256: d, ExpectedVault: m.vault, ExpectedVaultCodeSHA256: d, PoolID: m.poolID}}
}
func TestRandomStateBalancerStable(t *testing.T) {
	rr := rand.New(rand.NewSource(0xbeedc0de))
	coverage := [2][3]int{}
	ampCoverage, feeCoverage := [2]int{}, [2]int{}
	for i := 0; i < 200; i++ {
		m := rsvBalStableFixture(rr)
		if i < 5 {
			m.amp = big.NewInt(1000)
			m.fee = big.NewInt(1000000000000)
		}
		if i >= 5 && i < 10 {
			m.amp = big.NewInt(5000000)
			m.fee = big.NewInt(100000000000000000)
		}
		if m.amp.Uint64() == 1000 {
			ampCoverage[0]++
		}
		if m.amp.Uint64() == 5000000 {
			ampCoverage[1]++
		}
		if m.fee.Uint64() == 1000000000000 {
			feeCoverage[0]++
		}
		if m.fee.Uint64() == 100000000000000000 {
			feeCoverage[1]++
		}
		// stable.go's Balancer reader checks the second word width but does
		// not reject a nonzero isUpdating flag, so ten accepted samples pin that
		// observed behavior.
		if i < 10 {
			m.isUpdating = true
		}
		for j := range m.balances {
			if i >= j*5 && i < j*5+5 {
				m.balances[j] = big.NewInt(0)
			}
			if i >= 10+j*5 && i < 15+j*5 {
				m.balances[j] = big.NewInt(1)
			}
			if i >= 20+j*5 && i < 25+j*5 {
				m.balances[j] = new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 112), big.NewInt(1))
			}
			if m.balances[j].Sign() == 0 {
				coverage[j][0]++
			}
			if m.balances[j].Cmp(big.NewInt(1)) == 0 {
				coverage[j][1]++
			}
			if m.balances[j].BitLen() == 112 {
				coverage[j][2]++
			}
		}
		got, e := rsvBalStableAdapter(t, m).readStable(context.Background(), rsvBalStableConfig(m), m.anchor)
		if e != nil {
			t.Fatalf("bal stable valid %d fee=%s amp=%s scale=%s/%s: %v", i, m.fee, m.amp, m.scales[0], m.scales[1], e)
		}
		h := sha256.Sum256(m.code)
		hs := hex.EncodeToString(h[:])
		want := domain.Pool{Stable: &domain.StableState{CodeSHA256: hs, Vault: m.vault, VaultCodeSHA256: hs, PoolID: m.poolID, Rate0: domain.Amount(m.scales[0].String()), Rate1: domain.Amount(m.scales[1].String()), Amplification: domain.Amount(m.amp.String()), MaxIterations: 255}, ChainKey: "evm:31337", PoolID: m.pool, Protocol: "balancer-v2-stable2", Token0: m.tokens[0], Token1: m.tokens[1], Reserve0: domain.Amount(m.balances[0].String()), Reserve1: domain.Amount(m.balances[1].String()), FeeNumerator: m.fee.Uint64(), FeeDenominator: 1000000000000000000, AdapterVersion: "balancer-v2-stable2/stable-1", TokenBehavior: "standard"}
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("bal stable mismatch %d\n got=%#v\nwant=%#v", i, got, want)
		}
	}
	for j, c := range coverage {
		if c[0] < 5 || c[1] < 5 || c[2] < 5 {
			t.Fatalf("stable balance[%d] boundary coverage=%v", j, c)
		}
	}
	if ampCoverage[0] < 5 || ampCoverage[1] < 5 || feeCoverage[0] < 5 || feeCoverage[1] < 5 {
		t.Fatalf("stable amp/fee boundary coverage amp=%v fee=%v", ampCoverage, feeCoverage)
	}
}
func TestRandomStateBalancerStableInvalid(t *testing.T) {
	want := []string{"STABLE_ABI_SIZE", "BALANCER_POOL_ID_MISMATCH", "BALANCER_VAULT_REGISTRATION", "BALANCER_VAULT_PAUSED", "BALANCER_AMP_PRECISION"}
	for i := 0; i < 60; i++ {
		m := rsvBalStableFixture(rand.New(rand.NewSource(int64(12000 + i))))
		m.bad = i%5 + 1
		if _, e := rsvBalStableAdapter(t, m).readStable(context.Background(), rsvBalStableConfig(m), m.anchor); e == nil || rsvRootError(e) != want[i%5] {
			t.Fatalf("bal stable invalid admitted %d", i)
		}
	}
}
func TestRandomStateBalancerStableMutationGuards(t *testing.T) {
	for name, mutate := range map[string]func(*rsvBalStableModel){
		"balance-order": func(m *rsvBalStableModel) { m.swapBalances = true },
		"scaling-index": func(m *rsvBalStableModel) { m.swapScaling = true },
	} {
		m := rsvBalStableFixture(rand.New(rand.NewSource(0xdef000 + int64(len(name)))))
		mutate(m)
		got, err := rsvBalStableAdapter(t, m).readStable(context.Background(), rsvBalStableConfig(m), m.anchor)
		if err != nil {
			t.Fatalf("mutation %s was rejected before comparison: %v", name, err)
		}
		h := sha256.Sum256(m.code)
		hs := hex.EncodeToString(h[:])
		want := domain.Pool{Stable: &domain.StableState{CodeSHA256: hs, Vault: m.vault, VaultCodeSHA256: hs, PoolID: m.poolID, Rate0: domain.Amount(m.scales[0].String()), Rate1: domain.Amount(m.scales[1].String()), Amplification: domain.Amount(m.amp.String()), MaxIterations: 255}, ChainKey: "evm:31337", PoolID: m.pool, Protocol: "balancer-v2-stable2", Token0: m.tokens[0], Token1: m.tokens[1], Reserve0: domain.Amount(m.balances[0].String()), Reserve1: domain.Amount(m.balances[1].String()), FeeNumerator: m.fee.Uint64(), FeeDenominator: 1000000000000000000, AdapterVersion: "balancer-v2-stable2/stable-1", TokenBehavior: "standard"}
		if reflect.DeepEqual(got, want) {
			t.Fatalf("mutation %s was not observable", name)
		}
	}
}
func TestRandomStateBalancerStableOverflow(t *testing.T) {
	for i := 0; i < 10; i++ {
		m := rsvBalStableFixture(rand.New(rand.NewSource(int64(0xc000 + i))))
		m.balances[0] = new(big.Int).Lsh(big.NewInt(1), 112)
		_, err := rsvBalStableAdapter(t, m).readStable(context.Background(), rsvBalStableConfig(m), m.anchor)
		if err == nil || rsvRootError(err) != "V3_ABI_UNSIGNED_WIDTH" {
			t.Fatalf("stable overflow %d error=%v", i, err)
		}
	}
}

type rsvManagedRT struct {
	t            *testing.T
	s            *managedTestState
	rejectLatest bool
}

// Managed V2 numeric RPC surface encoded by this test. Identity/code getters
// remain pinned to the frozen bank, while every value listed below is generated
// here and written back to Calls before the parser runs.
//
// identity: getVault, getPoolId, getPool, isPoolFromFactory,
// getProtocolFeePercentagesProvider, getWeightedMath, getRecoveryModeHelper,
// getProtocolFeesCollector, vault, WETH, name, getCreationCodeContracts and
// getPauseConfiguration. These remain bank-pinned identities.
// pool: getPausedState, inRecoveryMode, getSwapEnabled, getMustAllowlistLPs,
// getManagementAumFeeParams, getProviderFeeId(0/2/3),
// getProtocolFeePercentageCache(3), getSwapFeePercentage,
// getNormalizedWeights, getScalingFactors, getPoolTokens, getPoolTokenInfo,
// totalSupply, getActualSupply, balanceOf(vault/manager/collector),
// getGradualSwapFeeUpdateParams, getGradualWeightUpdateParams and decimals.
// provider: getFeeTypePercentage(3), getFeeTypeMaximumPercentage(3).
// token/vault: balanceOf(vault), decimals, and the six-word breaker state.
// The ordinary ManagedPool path does not read storage slots.
// Provider IDs 0 and 2 remain fixed at their Solidity constructor constants.
// Recovery mode remains false because production requires an effective zero
// AUM fee in recovery, while this generator exercises nonzero AUM fees. BPT
// storage slots and allowlist subjects are not read by the ordinary profile.
// Pause-window end values and creation-code responses remain bank-pinned because
// verifyManagedV2Identity binds them to immutable template hashes.
type rsvManagedNumbers struct {
	balances, cash, managed, weights, scales     [2]*big.Int
	assetManagers                                [2]string
	decimals                                     [2]uint64
	lastBlock                                    uint64
	bptCash, totalSupply                         *big.Int
	actualSupply                                 *big.Int
	managerBPT, collectorBPT                     *big.Int
	fee, aum, live, cached                       *big.Int
	lastCollection                               uint64
	feeStart, feeEnd                             uint64
	weightStart, weightEnd                       uint64
	swapsEnabled, allowlist, paused, vaultPaused bool
}

func rsvBalWords(values ...*big.Int) string {
	var b strings.Builder
	b.WriteString("0x")
	for _, v := range values {
		b.WriteString(rsvBalWord(v))
	}
	return b.String()
}
func rsvSetManagedCall(s *managedTestState, to, signature, args, result string) {
	s.Calls[to+rsvBalSelector(signature)+args] = result
}
func rsvSetManagedWord(s *managedTestState, to, signature, args string, v *big.Int) {
	rsvSetManagedCall(s, to, signature, args, rsvBalWords(v))
}
func rsvManagedArg(address string) string { return hex.EncodeToString(managedV2AddressWord(address)) }
func rsvManagedUint(r *rand.Rand, bits uint) *big.Int {
	if bits <= 64 {
		return new(big.Int).SetUint64(r.Uint64() & ((uint64(1) << bits) - 1))
	}
	return new(big.Int).Rand(r, new(big.Int).Lsh(big.NewInt(1), bits))
}
func rsvManagedRandomNumbers(r *rand.Rand, timestamp, block uint64) *rsvManagedNumbers {
	n := &rsvManagedNumbers{fee: new(big.Int), aum: new(big.Int), live: new(big.Int), cached: new(big.Int)}
	for i := range n.balances {
		n.balances[i] = rsvManagedUint(r, 112)
		for j := 0; j < i; j++ {
			if n.balances[i].Cmp(n.balances[j]) == 0 {
				n.balances[i].Add(n.balances[i], big.NewInt(1))
			}
		}
		n.decimals[i] = uint64(r.Intn(19))
		n.scales[i] = new(big.Int).Exp(big.NewInt(10), new(big.Int).Sub(big.NewInt(36), new(big.Int).SetUint64(n.decimals[i])), nil)
		n.managed[i] = new(big.Int).Mod(rsvManagedUint(r, 112), new(big.Int).Add(n.balances[i], big.NewInt(1)))
		n.cash[i] = new(big.Int).Sub(n.balances[i], n.managed[i])
		n.assetManagers[i] = rsvAddress(200 + i)
	}
	n.weights[0] = new(big.Int).SetUint64(10000000000000000 + r.Uint64()%800000000000000001)
	n.weights[1] = new(big.Int).Sub(big.NewInt(1000000000000000000), n.weights[0])
	n.lastBlock = r.Uint64() % (block + 1)
	n.bptCash = rsvManagedUint(r, 112)
	n.aum.SetUint64(r.Uint64() % 950000000000000001)
	virtual := new(big.Int).Add(big.NewInt(1), rsvManagedUint(r, 96))
	n.totalSupply = new(big.Int).Add(n.bptCash, virtual)
	n.lastCollection = timestamp - r.Uint64()%1000000
	annual := new(big.Int).Mul(virtual, n.aum)
	annual.Quo(annual, new(big.Int).Sub(big.NewInt(1000000000000000000), n.aum))
	pending := new(big.Int).Mul(annual, new(big.Int).SetUint64(timestamp-n.lastCollection))
	pending.Quo(pending, big.NewInt(365*24*60*60))
	n.actualSupply = new(big.Int).Add(virtual, pending)
	n.managerBPT = rsvManagedUint(r, 64)
	n.collectorBPT = rsvManagedUint(r, 64)
	if new(big.Int).Add(n.managerBPT, n.collectorBPT).Cmp(n.totalSupply) > 0 {
		n.managerBPT.SetInt64(0)
		n.collectorBPT.SetInt64(0)
	}
	n.fee.SetUint64(1000000000000 + r.Uint64()%949999000000000001)
	n.live.SetUint64(r.Uint64() % 1000000000000000001)
	n.cached.SetUint64(r.Uint64() % 1000000000000000001)
	n.feeStart = timestamp - r.Uint64()%100000
	n.feeEnd = timestamp - r.Uint64()%50000
	if n.feeStart > n.feeEnd {
		n.feeStart = n.feeEnd
	}
	n.weightStart = timestamp - r.Uint64()%100000
	n.weightEnd = timestamp - r.Uint64()%50000
	if n.weightStart > n.weightEnd {
		n.weightStart = n.weightEnd
	}
	n.swapsEnabled = r.Intn(2) == 0
	n.allowlist = r.Intn(2) == 0
	n.paused = r.Intn(2) == 0
	n.vaultPaused = r.Intn(2) == 0
	return n
}
func rsvManagedNormalize(n *rsvManagedNumbers, timestamp uint64) {
	for i := range n.balances {
		if n.managed[i].Cmp(n.balances[i]) > 0 {
			n.managed[i].Set(n.balances[i])
		}
		n.cash[i].Sub(n.balances[i], n.managed[i])
		n.scales[i] = new(big.Int).Exp(big.NewInt(10), new(big.Int).Sub(big.NewInt(36), new(big.Int).SetUint64(n.decimals[i])), nil)
	}
	virtual := new(big.Int).Sub(n.totalSupply, n.bptCash)
	annual := new(big.Int).Mul(virtual, n.aum)
	annual.Quo(annual, new(big.Int).Sub(big.NewInt(1000000000000000000), n.aum))
	pending := new(big.Int).Mul(annual, new(big.Int).SetUint64(timestamp-n.lastCollection))
	pending.Quo(pending, big.NewInt(365*24*60*60))
	n.actualSupply.Add(virtual, pending)
}
func rsvManagedApplyNumbers(s *managedTestState, n *rsvManagedNumbers) {
	p := s.Pool.ID
	vault := s.Pool.MultiAsset.ExpectedVault
	poolID := s.Pool.MultiAsset.PoolID
	s.Pool.MultiAsset.ManagedV2.ExpectedManagementAUMFee = domain.Amount(n.aum.String())
	feeWords := rsvBalWords(new(big.Int).SetUint64(n.feeStart), new(big.Int).SetUint64(n.feeEnd), n.fee, n.fee)
	rsvSetManagedCall(s, p, "getGradualSwapFeeUpdateParams()", "", feeWords)
	weightWords := []*big.Int{new(big.Int).SetUint64(n.weightStart), new(big.Int).SetUint64(n.weightEnd), big.NewInt(128), big.NewInt(224), big.NewInt(2), n.weights[0], n.weights[1], big.NewInt(2), n.weights[0], n.weights[1]}
	rsvSetManagedCall(s, p, "getGradualWeightUpdateParams()", "", rsvBalWords(weightWords...))
	rsvSetManagedCall(s, p, "getNormalizedWeights()", "", rsvBalWords(big.NewInt(32), big.NewInt(2), n.weights[0], n.weights[1]))
	rsvSetManagedCall(s, p, "getScalingFactors()", "", rsvBalWords(big.NewInt(32), big.NewInt(2), n.scales[0], n.scales[1]))
	rsvSetManagedWord(s, p, "getSwapFeePercentage()", "", n.fee)
	rsvSetManagedCall(s, p, "getManagementAumFeeParams()", "", rsvBalWords(n.aum, new(big.Int).SetUint64(n.lastCollection)))
	rsvSetManagedCall(s, p, "getPausedState()", "", rsvBalWords(rsvBoolWord(n.paused), big.NewInt(1790553600), big.NewInt(1793145600)))
	rsvSetManagedCall(s, vault, "getPausedState()", "", rsvBalWords(rsvBoolWord(n.vaultPaused), big.NewInt(1775001600), big.NewInt(1777593600)))
	rsvSetManagedWord(s, p, "getSwapEnabled()", "", rsvBoolWord(n.swapsEnabled))
	rsvSetManagedWord(s, p, "getMustAllowlistLPs()", "", rsvBoolWord(n.allowlist))
	rsvSetManagedWord(s, p, "totalSupply()", "", n.totalSupply)
	rsvSetManagedWord(s, p, "getActualSupply()", "", n.actualSupply)
	rsvSetManagedWord(s, p, "getProtocolFeePercentageCache(uint256)", strings.Repeat("0", 63)+"3", n.cached)
	rsvSetManagedWord(s, s.Pool.MultiAsset.ManagedV2.ExpectedFeeProvider, "getFeeTypePercentage(uint256)", strings.Repeat("0", 63)+"3", n.live)
	// The cap is intentionally one wad. Both live and cached percentages are
	// generated below that cap so the production bound remains meaningful.
	rsvSetManagedWord(s, s.Pool.MultiAsset.ManagedV2.ExpectedFeeProvider, "getFeeTypeMaximumPercentage(uint256)", strings.Repeat("0", 63)+"3", big.NewInt(1000000000000000000))
	last := new(big.Int).SetUint64(n.lastBlock)
	poolTokens := []*big.Int{big.NewInt(96), big.NewInt(224), last, big.NewInt(3)}
	poolTokens = append(poolTokens, new(big.Int).SetBytes(managedV2AddressWord(p)), new(big.Int).SetBytes(managedV2AddressWord(s.Pool.Token0)), new(big.Int).SetBytes(managedV2AddressWord(s.Pool.Token1)), big.NewInt(3), n.bptCash, n.balances[0], n.balances[1])
	rsvSetManagedCall(s, vault, "getPoolTokens(bytes32)", poolID[2:], rsvBalWords(poolTokens...))
	for i, token := range []string{p, s.Pool.Token0, s.Pool.Token1} {
		balance := n.bptCash
		if i > 0 {
			balance = n.balances[i-1]
		}
		arg := poolID[2:] + rsvManagedArg(token)
		cash, managed, manager := balance, big.NewInt(0), big.NewInt(0)
		if i > 0 {
			cash, managed, manager = n.cash[i-1], n.managed[i-1], new(big.Int).SetBytes(managedV2AddressWord(n.assetManagers[i-1]))
		}
		rsvSetManagedCall(s, vault, "getPoolTokenInfo(bytes32,address)", arg, rsvBalWords(cash, managed, last, manager))
	}
	for i, token := range []string{s.Pool.Token0, s.Pool.Token1} {
		rsvSetManagedWord(s, token, "decimals()", "", new(big.Int).SetUint64(n.decimals[i]))
		rsvSetManagedWord(s, token, "balanceOf(address)", rsvManagedArg(vault), n.cash[i])
		rsvSetManagedCall(s, p, "getCircuitBreakerState(address)", rsvManagedArg(token), rsvBalWords(big.NewInt(0), big.NewInt(0), big.NewInt(0), big.NewInt(0), big.NewInt(0), big.NewInt(0)))
	}
	for addr, value := range map[string]*big.Int{vault: n.bptCash, s.Pool.MultiAsset.ManagedV2.ExpectedManager: n.managerBPT, s.Pool.MultiAsset.ManagedV2.ExpectedProtocolCollector: n.collectorBPT} {
		rsvSetManagedWord(s, p, "balanceOf(address)", rsvManagedArg(addr), value)
	}
}
func rsvBoolWord(v bool) *big.Int {
	if v {
		return big.NewInt(1)
	}
	return big.NewInt(0)
}

var rsvManagedBase struct {
	sync.Once
	pool domain.Pool
	err  error
}

func rsvManagedExpectedBase(t *testing.T) domain.Pool {
	rsvManagedBase.Do(func() {
		raw, e := os.ReadFile("../../../test/contracts/managed-v2-aum-pools.json")
		if e != nil {
			rsvManagedBase.err = e
			return
		}
		var doc struct {
			Cases []struct {
				SourcePool json.RawMessage `json:"source_pool"`
			} `json:"cases"`
		}
		if e = json.Unmarshal(raw, &doc); e != nil || len(doc.Cases) == 0 {
			rsvManagedBase.err = fmt.Errorf("managed expected source: %w", e)
			return
		}
		rsvManagedBase.err = json.Unmarshal(doc.Cases[0].SourcePool, &rsvManagedBase.pool)
	})
	if rsvManagedBase.err != nil {
		t.Fatal(rsvManagedBase.err)
	}
	return rsvManagedBase.pool
}
func rsvManagedExpected(t *testing.T, s *managedTestState, n *rsvManagedNumbers) domain.Pool {
	want := rsvManagedExpectedBase(t)
	want.FeeNumerator = n.fee.Uint64()
	want.Reserve0 = domain.Amount(n.balances[0].String())
	want.Reserve1 = domain.Amount(n.balances[1].String())
	ma := want.MultiAsset
	for i := range ma.Assets {
		ma.Assets[i].Balance = domain.Amount(n.balances[i].String())
		ma.Assets[i].Scaling = domain.Amount(n.scales[i].String())
	}
	ma.Weights = []domain.Amount{domain.Amount(n.weights[0].String()), domain.Amount(n.weights[1].String())}
	m := ma.ManagedV2
	m.Timestamp = 1767225600
	m.BlockNumber = 26
	virtual := new(big.Int).Sub(n.totalSupply, n.bptCash)
	pending := new(big.Int).Sub(n.actualSupply, virtual)
	m.TotalSupply = domain.Amount(n.totalSupply.String())
	m.ActualSupply = domain.Amount(n.actualSupply.String())
	m.VirtualSupply = domain.Amount(virtual.String())
	m.PendingAUM = domain.Amount(pending.String())
	m.VaultBPTCash = domain.Amount(n.bptCash.String())
	m.VaultBPTManaged = "0"
	m.VaultBPTActualBalance = domain.Amount(n.bptCash.String())
	m.ManagerBPTBalance = domain.Amount(n.managerBPT.String())
	m.ProtocolCollectorBPTBalance = domain.Amount(n.collectorBPT.String())
	m.ManagementAUMFee = domain.Amount(n.aum.String())
	m.LastCollectionTimestamp = uint32(n.lastCollection)
	m.LiveProviderAUMPercentage = domain.Amount(n.live.String())
	m.CachedProtocolAUMPercentage = domain.Amount(n.cached.String())
	m.SwapsEnabled = n.swapsEnabled
	m.AllowlistEnabled = n.allowlist
	m.Paused = n.paused
	m.VaultPaused = n.vaultPaused
	m.GradualFeeEnd = n.feeEnd
	m.GradualWeightEnd = n.weightEnd
	for i := range m.TokenInfo {
		m.TokenInfo[i].Cash = domain.Amount(n.cash[i].String())
		m.TokenInfo[i].Managed = domain.Amount(n.managed[i].String())
		m.TokenInfo[i].VaultActualBalance = domain.Amount(n.cash[i].String())
		m.TokenInfo[i].LastChangeBlock = n.lastBlock
		m.TokenInfo[i].AssetManager = n.assetManagers[i]
		m.TokenInfo[i].CircuitBreakerEnabled = false
	}
	return want
}

func rsvManagedFixtureNoPort(t *testing.T, index int, mutate func(*managedTestState)) (Adapter, *managedTestState) {
	b := managedLoadBank(t)
	scenario := b.Scenarios[index]
	var snap managedBankSnapshot
	b.decode(t, scenario.Source, "snapshot", &snap)
	codes := map[string]string{}
	for _, ref := range snap.Accounts {
		var a struct {
			Address string
			Code    managedBankRef
		}
		b.decode(t, ref, "account", &a)
		var c struct{ Hex string }
		b.decode(t, a.Code, "code", &c)
		codes[a.Address] = c.Hex
	}
	ids := map[string]string{}
	for _, ref := range b.Reference.Identities {
		var x managedBankIdentity
		b.decode(t, ref, "identity", &x)
		ids[x.Label] = x.Address
		var c struct{ Hex string }
		b.decode(t, x.Code, "code", &c)
		if _, ok := codes[x.Address]; !ok {
			codes[x.Address] = c.Hex
		}
	}
	calls := map[string]string{}
	for _, ref := range snap.Getters {
		var g managedBankGetter
		b.decode(t, ref, "getter", &g)
		calls[g.To+g.Data] = g.Result
	}
	m := &config.ManagedV2PoolConfig{ExpectedFactory: ids["ManagedPoolFactory"], ExpectedFactoryCodeSHA256: managedDigest(codes[ids["ManagedPoolFactory"]]), ExpectedPoolRuntimeTemplateSHA256: managedV2Templates["ManagedPool"].SHA256, ExpectedFeeProvider: ids["ProtocolFeePercentagesProvider"], ExpectedFeeProviderCodeSHA256: managedDigest(codes[ids["ProtocolFeePercentagesProvider"]]), ExpectedProtocolCollector: ids["ProtocolFeesCollector"], ExpectedProtocolCollectorCodeSHA256: managedDigest(codes[ids["ProtocolFeesCollector"]]), ExpectedManager: scenario.Configuration.Owner, ExpectedProviderFeeID: domain.Amount(snap.State.ProviderID), ExpectedManagementAUMFee: domain.Amount(snap.State.Annual)}
	for _, role := range []string{"circuit-breaker-lib", "managed-pool-add-remove-token-lib", "managed-pool-amm-lib", "external-weighted-math", "recovery-mode-helper"} {
		name := managedV2Roles[role]
		addr := ids[name]
		m.Dependencies = append(m.Dependencies, domain.ManagedV2Dependency{Role: role, Address: addr, CodeSHA256: managedDigest(codes[addr]), TemplateSHA256: managedV2Templates[name].SHA256})
	}
	v := &config.MultiAssetConfig{ExpectedCodeSHA256: managedDigest(codes[scenario.Pool]), ExpectedVault: ids["Vault"], ExpectedVaultCodeSHA256: managedDigest(codes[ids["Vault"]]), PoolID: snap.State.PoolID, TokenPolicy: "standard-no-bpt", ManagedV2: m}
	for _, token := range scenario.Underlying {
		v.Tokens = append(v.Tokens, config.MultiTokenConfig{Token: token, ExpectedCodeSHA256: managedDigest(codes[token])})
	}
	p := config.PoolConfig{ID: scenario.Pool, Protocol: domain.ManagedV2Protocol, Token0: scenario.Underlying[0], Token1: scenario.Underlying[1], MultiAsset: v}
	var header map[string]any
	b.decode(t, snap.Header, "header", &header)
	for _, part := range b.Reference.FactoryStorage.Contracts {
		var c struct{ Hex string }
		b.decode(t, part.Code, "code", &c)
		codes[part.Address] = c.Hex
	}
	state := &managedTestState{Codes: codes, Calls: calls, Header: header, Pool: p}
	if mutate != nil {
		mutate(state)
	}
	return Adapter{Client: rpc.New([]string{"memory://rsv-managed"}, time.Second, 4<<20), Chain: config.Chain{Key: "evm:31337", Pools: []config.PoolConfig{state.Pool}}}, state
}

func (r rsvManagedRT) RoundTrip(req *http.Request) (*http.Response, error) {
	body, _ := io.ReadAll(req.Body)
	var q struct {
		ID     json.RawMessage   `json:"id"`
		Method string            `json:"method"`
		Params []json.RawMessage `json:"params"`
	}
	_ = json.Unmarshal(body, &q)
	if q.Method == "eth_getCode" || q.Method == "eth_call" || q.Method == "eth_getStorageAt" {
		var at map[string]any
		if len(q.Params) == 0 || json.Unmarshal(q.Params[len(q.Params)-1], &at) != nil || at["blockHash"] != r.s.Header["hash"] || at["requireCanonical"] != true || len(at) != 2 {
			r.t.Fatalf("managed anchor mismatch: %#v", at)
		}
	}
	var out any
	switch q.Method {
	case "eth_getBlockByNumber":
		var tag string
		_ = json.Unmarshal(q.Params[0], &tag)
		if tag == "latest" && r.rejectLatest {
			return nil, errors.New("unexpected latest block request")
		}
		out = r.s.Header
	case "eth_getCode":
		var to string
		_ = json.Unmarshal(q.Params[0], &to)
		code, ok := r.s.Codes[to]
		if !ok {
			r.t.Fatalf("managed unexpected code address %s", to)
		}
		out = code
	case "eth_getStorageAt":
		var to, slot string
		_ = json.Unmarshal(q.Params[0], &to)
		_ = json.Unmarshal(q.Params[1], &slot)
		value, ok := r.s.Storage[to+slot]
		if !ok {
			r.t.Fatalf("managed unexpected storage request %s %s", to, slot)
		}
		out = value
	case "eth_call":
		var c map[string]string
		_ = json.Unmarshal(q.Params[0], &c)
		out = r.s.Calls[c["to"]+c["data"]]
	default:
		r.t.Fatalf("managed unexpected %s", q.Method)
	}
	if out == nil || out == "" {
		out = "0x"
	}
	b, _ := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": json.RawMessage(q.ID), "result": out})
	return &http.Response{StatusCode: 200, Header: make(http.Header), Body: io.NopCloser(bytes.NewReader(b))}, nil
}
func TestRandomStateManagedV2(t *testing.T) {
	rng := rand.New(rand.NewSource(0xceedc0de))
	a, s := rsvManagedFixtureNoPort(t, 0, nil)
	a.Client.HTTP.Transport = rsvManagedRT{t: t, s: s}
	coverage := make(map[string]int)
	for i := 0; i < 200; i++ {
		n := rsvManagedRandomNumbers(rng, 1767225600, 26)
		if i < 5 {
			n.balances[0] = big.NewInt(0)
			n.balances[1] = big.NewInt(1)
			n.lastBlock = 0
			n.lastCollection = 1767225600
			n.decimals[0] = 0
			n.decimals[1] = 18
			n.fee.SetUint64(1000000000000)
			n.aum.SetInt64(0)
			n.live.SetInt64(0)
			n.cached.SetInt64(0)
			n.feeStart = 0
			n.feeEnd = 0
			n.weightStart = 0
			n.weightEnd = 0
			n.swapsEnabled = false
			n.allowlist = false
			n.paused = false
			n.vaultPaused = false
		}
		if i >= 5 && i < 10 {
			n.balances[0] = new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 112), big.NewInt(1))
			n.balances[1] = new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 112), big.NewInt(2))
			n.lastBlock = 26
			n.lastCollection = 0
			n.decimals[0] = 18
			n.decimals[1] = 0
			n.fee.SetUint64(950000000000000000)
			n.aum.SetUint64(950000000000000000)
			n.live.SetUint64(1000000000000000000)
			n.cached.SetUint64(1000000000000000000)
			n.feeStart = 1767225600
			n.feeEnd = 1767225600
			n.weightStart = 1767225600
			n.weightEnd = 1767225600
			n.swapsEnabled = true
			n.allowlist = true
			n.paused = true
			n.vaultPaused = true
		}
		if i >= 10 && i < 15 {
			n.balances[0] = big.NewInt(1)
			n.balances[1] = big.NewInt(0)
		}
		if i < 5 {
			n.weights[0] = big.NewInt(10000000000000000)
			n.weights[1] = big.NewInt(990000000000000000)
		}
		if i >= 5 && i < 10 {
			n.weights[0] = big.NewInt(980000000000000000)
			n.weights[1] = big.NewInt(20000000000000000)
		}
		rsvManagedNormalize(n, 1767225600)
		for j, b := range n.balances {
			if b.Sign() == 0 {
				coverage[fmt.Sprintf("balance%d-zero", j)]++
			}
			if b.Cmp(big.NewInt(1)) == 0 {
				coverage[fmt.Sprintf("balance%d-one", j)]++
			}
			if b.BitLen() == 112 {
				coverage[fmt.Sprintf("balance%d-max", j)]++
			}
		}
		if n.lastBlock == 0 {
			coverage["last-zero"]++
		}
		if n.weights[0].Uint64() == 10000000000000000 {
			coverage["weight-min"]++
		}
		if n.weights[0].Uint64() == 980000000000000000 {
			coverage["weight-max"]++
		}
		if n.lastBlock == 26 {
			coverage["last-max"]++
		}
		if n.lastCollection == 0 {
			coverage["collection-zero"]++
		}
		if n.lastCollection == 1767225600 {
			coverage["collection-max"]++
		}
		if n.feeStart == 0 {
			coverage["fee-time-zero"]++
		}
		if n.feeEnd == 1767225600 {
			coverage["fee-time-max"]++
		}
		if n.weightStart == 0 {
			coverage["weight-time-zero"]++
		}
		if n.weightEnd == 1767225600 {
			coverage["weight-time-max"]++
		}
		if n.fee.Uint64() == 1000000000000 {
			coverage["fee-min"]++
		}
		if n.fee.Uint64() == 950000000000000000 {
			coverage["fee-max"]++
		}
		if n.aum.Sign() == 0 {
			coverage["aum-zero"]++
		}
		if n.aum.Uint64() == 950000000000000000 {
			coverage["aum-max"]++
		}
		if n.live.Sign() == 0 {
			coverage["live-zero"]++
		}
		if n.live.Uint64() == 1000000000000000000 {
			coverage["live-max"]++
		}
		if n.cached.Sign() == 0 {
			coverage["cached-zero"]++
		}
		if n.cached.Uint64() == 1000000000000000000 {
			coverage["cached-max"]++
		}
		for j, d := range n.decimals {
			if d == 0 {
				coverage[fmt.Sprintf("decimals%d-zero", j)]++
			}
			if d == 18 {
				coverage[fmt.Sprintf("decimals%d-max", j)]++
			}
		}
		if !n.swapsEnabled {
			coverage["swaps-false"]++
		}
		if n.swapsEnabled {
			coverage["swaps-true"]++
		}
		if !n.allowlist {
			coverage["allowlist-false"]++
		}
		if n.allowlist {
			coverage["allowlist-true"]++
		}
		rsvManagedApplyNumbers(s, n)
		_, p, e := a.ReadState(context.Background(), s.Header["number"].(string), false)
		if e != nil || len(p) != 1 || p[0].MultiAsset == nil || p[0].MultiAsset.ManagedV2 == nil {
			t.Fatalf("managed valid %d: %v", i, e)
		}
		want := rsvManagedExpected(t, s, n)
		if !reflect.DeepEqual(p[0], want) {
			t.Fatalf("managed mismatch %d\n got=%#v\nwant=%#v", i, p[0], want)
		}
	}
	for key, count := range coverage {
		if count < 5 {
			t.Fatalf("managed packed coverage %s=%d", key, count)
		}
	}
}
func TestRandomStateManagedV2ScheduleStates(t *testing.T) {
	// managed_v2.go explicitly rejects a schedule whose end is after the source
	// timestamp. The two active categories are therefore negative samples. The
	// ended category is covered by the 200 valid random states above.
	a, s := rsvManagedFixtureNoPort(t, 0, nil)
	a.Client.HTTP.Transport = rsvManagedRT{t: t, s: s}
	rng := rand.New(rand.NewSource(0xceedc0df))
	counts := [3]int{}
	for category := 0; category < 3; category++ {
		for i := 0; i < 30; i++ {
			n := rsvManagedRandomNumbers(rng, 1767225600, 26)
			rsvManagedApplyNumbers(s, n)
			if category == 0 {
				n.feeStart, n.feeEnd = 1767225700, 1767225800
				n.weightStart, n.weightEnd = 1767225700, 1767225800
			} else if category == 1 {
				n.feeStart, n.feeEnd = 1767225500, 1767225700
				n.weightStart, n.weightEnd = 1767225500, 1767225700
			} else {
				_, pools, err := a.ReadState(context.Background(), s.Header["number"].(string), false)
				if err != nil || len(pools) != 1 || !reflect.DeepEqual(pools[0], rsvManagedExpected(t, s, n)) {
					t.Fatalf("ended schedule sample %d error=%v", i, err)
				}
				counts[category]++
				continue
			}
			feeKey := s.Pool.ID + rsvBalSelector("getGradualSwapFeeUpdateParams()")
			s.Calls[feeKey] = rsvBalWords(new(big.Int).SetUint64(n.feeStart), new(big.Int).SetUint64(n.feeEnd), n.fee, n.fee)
			weightKey := s.Pool.ID + rsvBalSelector("getGradualWeightUpdateParams()")
			s.Calls[weightKey] = rsvBalWords(new(big.Int).SetUint64(n.weightStart), new(big.Int).SetUint64(n.weightEnd), big.NewInt(128), big.NewInt(224), big.NewInt(2), n.weights[0], n.weights[1], big.NewInt(2), n.weights[0], n.weights[1])
			_, _, err := a.ReadState(context.Background(), s.Header["number"].(string), false)
			if err == nil || rsvRootError(err) != "MANAGED_V2_ACTIVE_FEE_SCHEDULE_UNSUPPORTED" {
				t.Fatalf("schedule category %d sample %d error=%v", category, i, err)
			}
			counts[category]++
		}
	}
	if counts != [3]int{30, 30, 30} {
		t.Fatalf("schedule coverage=%v", counts)
	}
}
func rsvSwapManagedWords(raw string, i, j int) string {
	words := make([]string, 0, (len(raw)-2)/64)
	for at := 2; at < len(raw); at += 64 {
		words = append(words, raw[at:at+64])
	}
	words[i], words[j] = words[j], words[i]
	return "0x" + strings.Join(words, "")
}
func TestRandomStateManagedV2MutationGuards(t *testing.T) {
	for name, mutate := range map[string]func(*managedTestState){
		"balance-order": func(s *managedTestState) {
			key := s.Pool.MultiAsset.ExpectedVault + rsvBalSelector("getPoolTokens(bytes32)") + s.Pool.MultiAsset.PoolID[2:]
			s.Calls[key] = rsvSwapManagedWords(s.Calls[key], 8, 9)
		},
		"schedule-field": func(s *managedTestState) {
			key := s.Pool.ID + rsvBalSelector("getGradualWeightUpdateParams()")
			raw := rsvBalWords(big.NewInt(1767225590), big.NewInt(1767225599), big.NewInt(128), big.NewInt(224), big.NewInt(2), big.NewInt(800000000000000000), big.NewInt(200000000000000000), big.NewInt(2), big.NewInt(800000000000000000), big.NewInt(200000000000000000))
			s.Calls[key] = rsvSwapManagedWords(raw, 0, 1)
		},
	} {
		a, s := rsvManagedFixtureNoPort(t, 0, nil)
		rsvManagedApplyNumbers(s, rsvManagedRandomNumbers(rand.New(rand.NewSource(int64(0xa000+len(name)))), 1767225600, 26))
		mutate(s)
		a.Client.HTTP.Transport = rsvManagedRT{t: t, s: s}
		_, _, err := a.ReadState(context.Background(), s.Header["number"].(string), false)
		if err == nil {
			t.Fatalf("managed mutation %s was accepted", name)
		}
	}
	// A latest-tag substitution must be visible to the anchored transport.
	a, s := rsvManagedFixtureNoPort(t, 0, nil)
	a.Client.HTTP.Transport = rsvManagedRT{t: t, s: s, rejectLatest: true}
	if _, _, err := a.ReadState(context.Background(), "latest", false); err == nil {
		t.Fatal("latest block mutation was accepted")
	}
}
func TestRandomStateManagedV2Invalid(t *testing.T) {
	want := []string{"V3_ABI_UNSIGNED_WIDTH", "MANAGED_V2_ARRAY_SIZE", "MANAGED_V2_CODE_HASH", "MANAGED_V2_DECIMALS", "MANAGED_V2_PROVIDER_FEE_ID"}
	for i := 0; i < 60; i++ {
		a, s := rsvManagedFixtureNoPort(t, 0, nil)
		rsvManagedApplyNumbers(s, rsvManagedRandomNumbers(rand.New(rand.NewSource(int64(0x9000+i))), 1767225600, 26))
		switch i % 5 {
		case 0:
			s.Calls[s.Pool.ID+rsvBalSelector("getSwapEnabled()")] = "0x" + strings.Repeat("0", 63) + "2"
		case 1:
			s.Calls[s.Pool.ID+rsvBalSelector("getNormalizedWeights()")] = "0x"
		case 2:
			s.Codes[s.Pool.ID] = "0x6001"
		case 3:
			s.Calls[s.Pool.Token0+rsvBalSelector("decimals()")] = "0x" + strings.Repeat("0", 62) + "13"
		case 4:
			s.Calls[s.Pool.ID+rsvBalSelector("getProviderFeeId(uint256)")+strings.Repeat("0", 63)+"3"] = "0x" + strings.Repeat("0", 64)
		}
		a.Client.HTTP.Transport = rsvManagedRT{t: t, s: s}
		_, _, e := a.ReadState(context.Background(), s.Header["number"].(string), false)
		if e == nil || rsvRootError(e) != want[i%5] {
			t.Fatalf("managed invalid admitted %d", i)
		}
	}
}
