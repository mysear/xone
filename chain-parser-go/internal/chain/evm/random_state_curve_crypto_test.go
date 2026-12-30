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
	"sync"
	"testing"
	"time"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

var (
	rscCryptoFixtureOnce sync.Once
	rscCryptoTemplate    []byte
	rscCryptoLPCode      []byte
	rscCryptoFixtureErr  error
)

func rscCryptoFixtureCode(t *testing.T) ([]byte, []byte) {
	rscCryptoFixtureOnce.Do(func() {
		raw, err := os.ReadFile("../../../test/contracts/curve-crypto-runtime-template.json")
		if err != nil {
			rscCryptoFixtureErr = err
			return
		}
		var f struct {
			Template string `json:"runtime_template_hex"`
			LP       string `json:"lp_runtime_hex"`
		}
		if err := json.Unmarshal(raw, &f); err != nil {
			rscCryptoFixtureErr = err
			return
		}
		rscCryptoTemplate, err = hex.DecodeString(f.Template)
		if err != nil {
			rscCryptoFixtureErr = err
			return
		}
		rscCryptoLPCode, err = hex.DecodeString(f.LP)
		if err != nil {
			rscCryptoFixtureErr = err
		}
	})
	if rscCryptoFixtureErr != nil {
		t.Fatal(rscCryptoFixtureErr)
	}
	return append([]byte(nil), rscCryptoTemplate...), append([]byte(nil), rscCryptoLPCode...)
}

// rscCryptoModel is an independent storage/ABI model for CurveCryptoSwap2.
// The runtime template and immutable tail are encoded here, while every
// mutable value remains a logical big.Int retained by the test generator.
type rscCryptoModel struct {
	code, lpCode, tokenCode []byte
	pool, lp                string
	tokens                  [2]string
	decimals                [2]uint64
	slots                   map[uint64]*big.Int
	balances                [2]*big.Int
	rawBalances             [2]*big.Int
	seen                    map[string]bool
	badCode, swapCoins      bool
	shortReturn, badKilled  bool
	badFee, badStorage      bool
}

type rscCryptoRoundTripper struct {
	t *testing.T
	m *rscCryptoModel
	a map[string]any
}

func (r rscCryptoRoundTripper) RoundTrip(req *http.Request) (*http.Response, error) {
	body, _ := io.ReadAll(req.Body)
	var q struct {
		ID     json.RawMessage   `json:"id"`
		Method string            `json:"method"`
		Params []json.RawMessage `json:"params"`
	}
	if json.Unmarshal(body, &q) != nil || len(q.Params) < 2 {
		r.t.Fatalf("bad crypto rpc request")
	}
	if r.m.seen == nil {
		r.m.seen = map[string]bool{}
	}
	if q.Method == "eth_getCode" {
		var to string
		_ = json.Unmarshal(q.Params[0], &to)
		r.m.seen["code:"+to] = true
	} else if q.Method == "eth_getStorageAt" {
		var slot string
		_ = json.Unmarshal(q.Params[1], &slot)
		r.m.seen["storage:"+slot] = true
	} else if q.Method == "eth_call" {
		var call map[string]string
		_ = json.Unmarshal(q.Params[0], &call)
		r.m.seen["call:"+call["to"]+":"+call["data"]] = true
	}
	var at map[string]any
	if json.Unmarshal(q.Params[len(q.Params)-1], &at) != nil || !reflect.DeepEqual(at, r.a) {
		r.t.Fatalf("crypto anchor mismatch: %#v", at)
	}
	word := func(v *big.Int) string { return "0x" + rscWord(v) }
	addrWord := func(s string) string { return "0x" + strings.Repeat("0", 24) + s[2:] }
	result := "0x"
	switch q.Method {
	case "eth_getCode":
		var to string
		_ = json.Unmarshal(q.Params[0], &to)
		code := r.m.tokenCode
		if to == r.m.pool {
			code = r.m.code
		} else if to == r.m.lp {
			code = r.m.lpCode
		} else if to != r.m.tokens[0] && to != r.m.tokens[1] {
			r.t.Fatalf("unexpected crypto code target %s", to)
		}
		if r.m.badCode && to == r.m.pool {
			code = []byte{1, 2, 3}
		}
		result = "0x" + hex.EncodeToString(code)
	case "eth_getStorageAt":
		var slot string
		_ = json.Unmarshal(q.Params[1], &slot)
		var n uint64
		_, _ = fmt.Sscanf(slot, "0x%x", &n)
		if r.m.badStorage {
			result = "0x01"
		} else if v, ok := r.m.slots[n]; ok {
			if r.m.badKilled && n == 32 {
				result = word(big.NewInt(1))
			} else if r.m.badFee && n == 17 {
				result = word(big.NewInt(4000000))
			} else {
				result = word(v)
			}
		} else {
			r.t.Fatalf("unexpected crypto storage slot %d", n)
		}
	case "eth_call":
		var c map[string]string
		_ = json.Unmarshal(q.Params[0], &c)
		data := c["data"]
		sel := data[:10]
		switch sel {
		case "0xfc0c546a":
			result = addrWord(r.m.lp)
		case "0x07546172":
			result = addrWord(r.m.pool)
		case selectorCoins:
			var i uint64
			_, _ = fmt.Sscanf(data[10:], "%x", &i)
			if r.m.swapCoins {
				i = 1 - i
			}
			result = addrWord(r.m.tokens[i])
		case selectorDecimalsWeighted:
			var token string
			_ = json.Unmarshal(q.Params[0], &c)
			token = c["to"]
			if token == r.m.tokens[0] {
				result = word(new(big.Int).SetUint64(r.m.decimals[0]))
			} else if token == r.m.tokens[1] {
				result = word(new(big.Int).SetUint64(r.m.decimals[1]))
			} else {
				r.t.Fatalf("unexpected crypto decimals target %s", token)
			}
		case "0x18160ddd":
			result = word(r.m.slots[40])
		case "0x70a08231":
			if c["to"] == r.m.lp {
				result = word(r.m.slots[41])
			} else if c["to"] == r.m.tokens[0] {
				result = word(r.m.rawBalances[0])
			} else {
				result = word(r.m.rawBalances[1])
			}
		default:
			r.t.Fatalf("unexpected crypto selector %s", sel)
		}
		if r.m.badKilled && sel == "0x18160ddd" {
			result = word(big.NewInt(0))
		}
		if r.m.badFee && sel == "0x70a08231" {
			result = word(big.NewInt(0))
		}
	default:
		r.t.Fatalf("unexpected crypto rpc method %s", q.Method)
	}
	if r.m.shortReturn && q.Method == "eth_call" {
		result = "0x01"
	}
	out, _ := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": json.RawMessage(q.ID), "result": result})
	return &http.Response{StatusCode: 200, Header: make(http.Header), Body: io.NopCloser(bytes.NewReader(out))}, nil
}

func rscCryptoFixture(t *testing.T, r *rand.Rand) *rscCryptoModel {
	template, lpCode := rscCryptoFixtureCode(t)
	m := &rscCryptoModel{pool: rscPool, lp: rscAddress(99), tokens: [2]string{rscAddress(1), rscAddress(2)}, lpCode: lpCode, tokenCode: []byte{0x60, 2,
		0x55}, slots: map[uint64]*big.Int{}}
	tail := make([]byte, 160)
	vals := []*big.Int{big.NewInt(99), big.NewInt(1), big.NewInt(2), big.NewInt(1), big.NewInt(1)}
	for i, v := range vals {
		v.FillBytes(tail[i*32 : (i+1)*32])
	}
	m.code = append(append([]byte{}, template...), tail...)
	if len(m.code) != curveCryptoRuntimeBytes+curveCryptoImmutableBytes {
		t.Fatalf("crypto fixture length %d", len(m.code))
	}
	for _, s := range []uint64{1, 2, 3, 4, 6, 8, 9, 11, 13, 15, 17, 18, 19, 23, 24, 25, 28, 29, 30, 31, 32, 36} {
		m.slots[s] = new(big.Int).SetUint64(r.Uint64() & ((uint64(1) << 62) - 1))
	}
	for i := 0; i < 2; i++ {
		m.decimals[i] = uint64(r.Intn(19))
		m.slots[23+uint64(i)] = new(big.Int).Lsh(new(big.Int).SetUint64(1+r.Uint64()), 130)
		m.slots[23+uint64(i)].Add(m.slots[23+uint64(i)], new(big.Int).SetUint64(r.Uint64()))
		m.balances[i] = new(big.Int).Set(m.slots[23+uint64(i)])
		m.rawBalances[i] = new(big.Int).Add(m.balances[i], new(big.Int).SetUint64(1+r.Uint64()%1000000))
	}
	amp := uint64(4000) + r.Uint64()%3996000000
	gamma := uint64(10000000000) + r.Uint64()%19999990000000000
	m.slots[6] = new(big.Int).Lsh(new(big.Int).SetUint64(amp), 128)
	m.slots[6].Or(m.slots[6], new(big.Int).SetUint64(gamma))
	m.slots[1] = new(big.Int).Lsh(new(big.Int).SetUint64(1+r.Uint64()), 130)
	m.slots[1].Add(m.slots[1], new(big.Int).SetUint64(r.Uint64()))
	m.slots[2] = new(big.Int).SetUint64(1 + r.Uint64())
	m.slots[3] = new(big.Int).SetUint64(1 + r.Uint64())
	m.slots[9] = new(big.Int).SetUint64(1 + r.Uint64()%1000000000000000000)
	m.slots[11] = new(big.Int).SetUint64(1 + r.Uint64()%999999999999999999)
	m.slots[13] = new(big.Int).SetUint64(1 + r.Uint64()%1000000000000000000)
	m.slots[15] = new(big.Int).SetUint64(1 + r.Uint64()%604798)
	m.slots[18] = new(big.Int).SetUint64(500000 + r.Uint64()%9999500000)
	m.slots[25] = new(big.Int).SetUint64(1 + r.Uint64())
	m.slots[28] = new(big.Int).SetUint64(1 + r.Uint64())
	m.slots[29] = new(big.Int).SetUint64(1 + r.Uint64())
	m.slots[30] = new(big.Int).SetUint64(1 + r.Uint64())
	m.slots[4] = new(big.Int).SetUint64(r.Uint64() % 101)
	m.slots[8] = new(big.Int).SetUint64(uint64(r.Intn(2)))
	m.slots[17] = big.NewInt(3000000)
	m.slots[19] = new(big.Int).SetUint64(1 + r.Uint64()%10000000000)
	m.slots[31] = new(big.Int).SetUint64(uint64(r.Intn(2)))
	m.slots[32] = big.NewInt(0)
	m.slots[36] = new(big.Int).SetUint64(100 + r.Uint64()%100000)
	m.slots[40] = new(big.Int).Lsh(new(big.Int).SetUint64(1+r.Uint64()), 130)
	m.slots[40].Add(m.slots[40], new(big.Int).SetUint64(r.Uint64()))
	m.slots[41] = new(big.Int).Mod(new(big.Int).SetUint64(r.Uint64()), new(big.Int).Set(m.slots[40]))
	if m.slots[41].Sign() == 0 {
		m.slots[41] = big.NewInt(1)
	}
	if m.slots[18].Cmp(m.slots[17]) <= 0 {
		m.slots[18] = new(big.Int).Add(m.slots[17], big.NewInt(1))
	}
	for i := 0; i < 2; i++ {
		precision := new(big.Int).Exp(big.NewInt(10), big.NewInt(int64(18-m.decimals[i])), nil)
		precision.FillBytes(m.code[curveCryptoRuntimeBytes+96+i*32 : curveCryptoRuntimeBytes+128+i*32])
	}
	return m
}

func rscCryptoAdapter(t *testing.T, m *rscCryptoModel, anchor map[string]any) *Adapter {
	m.seen = map[string]bool{}
	c := rpc.New([]string{"memory://rsc-crypto"}, time.Second, 1<<20)
	c.HTTP.Transport = rscCryptoRoundTripper{t: t, m: m, a: anchor}
	return &Adapter{Client: c, Chain: config.Chain{Key: "evm:31337"}}
}

func rscAssertCryptoRequested(t *testing.T, m *rscCryptoModel, ramp bool) {
	t.Helper()
	for _, address := range []string{m.pool, m.lp, m.tokens[0], m.tokens[1]} {
		if !m.seen["code:"+address] {
			t.Fatalf("declared crypto code was not requested: %s", address)
		}
	}
	slots := []uint64{1, 2, 3, 4, 6, 8, 9, 11, 13, 15, 17, 18, 19, 23, 24, 25, 28, 29, 30, 31, 32, 36}
	if ramp {
		slots = append(slots, 5, 7)
	}
	for _, slot := range slots {
		if !m.seen[fmt.Sprintf("storage:0x%x", slot)] {
			t.Fatalf("declared crypto slot was not requested: %d", slot)
		}
	}
	for i, token := range m.tokens {
		coins := fmt.Sprintf("call:%s:%s%064x", m.pool, selectorCoins, i)
		decimals := "call:" + token + ":" + selectorDecimalsWeighted
		balance := "call:" + token + ":0x70a08231" + strings.Repeat("0", 24) + m.pool[2:]
		if !m.seen[coins] || !m.seen[decimals] || !m.seen[balance] {
			t.Fatalf("declared crypto token reply was not requested: %d", i)
		}
	}
	for _, key := range []string{
		"call:" + m.pool + ":0xfc0c546a",
		"call:" + m.lp + ":0x07546172",
		"call:" + m.lp + ":0x18160ddd",
		"call:" + m.lp + ":0x70a08231" + strings.Repeat("0", 24) + fmt.Sprintf("%040x", m.slots[36]),
	} {
		if !m.seen[key] {
			t.Fatalf("declared crypto call was not requested: %s", key)
		}
	}
}

func rscCryptoConfig(m *rscCryptoModel) config.PoolConfig {
	ph := sha256.Sum256(m.code)
	th := sha256.Sum256(m.tokenCode)
	return config.PoolConfig{ID: m.pool, Protocol: "curve-crypto2-full", Token0: m.tokens[0], Token1: m.tokens[1], FeeNumerator: m.slots[17].Uint64(),
		FeeDenominator: 10000000000, MultiAsset: &config.MultiAssetConfig{ExpectedCodeSHA256: hex.EncodeToString(ph[:]), ExpectedLPToken: m.lp,
			ExpectedLPTokenCodeSHA256: domain.CurveCryptoLPCodeSHA256, TokenPolicy: "standard-no-bpt", Tokens: []config.MultiTokenConfig{{Token: m.tokens[0],
				ExpectedCodeSHA256: hex.EncodeToString(th[:])}, {Token: m.tokens[1], ExpectedCodeSHA256: hex.EncodeToString(th[:])}}}}
}
func rscApplyCryptoBoundary(m *rscCryptoModel, i int) {
	if i%6 >= 3 {
		return
	}
	packed := new(big.Int)
	amp, gamma := uint64(4000), uint64(10000000000)
	switch i % 6 {
	case 0:
		amp = 4000000000
	case 1:
		gamma = 19999999999999999
	case 2:
		amp = 4000000000
	case 3:
		gamma = 19999999999999999
	case 4:
		amp = 4000
	case 5:
		gamma = 10000000000
	}
	packed.Lsh(new(big.Int).SetUint64(amp), 128)
	packed.Or(packed, new(big.Int).SetUint64(gamma))
	m.slots[6] = packed
}

func rscCryptoExpected(m *rscCryptoModel, protocol string, a map[string]any, block domain.BlockRef) domain.Pool {
	ph := sha256.Sum256(m.code)
	th := sha256.Sum256(m.tokenCode)
	assets := make([]domain.MultiAsset, 2)
	for j := range assets {
		precision := new(big.Int).Exp(big.NewInt(10), big.NewInt(int64(18-m.decimals[j])), nil)
		scaling := new(big.Int).Mul(precision, big.NewInt(1000000000000000000))
		assets[j] = domain.MultiAsset{Token: m.tokens[j], Balance: domain.Amount(m.slots[23+uint64(j)].String()), Scaling: domain.Amount(scaling.String()),
			CodeSHA256: hex.EncodeToString(th[:])}
	}
	packed := m.slots[6]
	amp := new(big.Int).Rsh(new(big.Int).Set(packed), 128)
	gamma := new(big.Int).And(new(big.Int).Set(packed), new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 128), big.NewInt(1)))
	receiver := "0x" + fmt.Sprintf("%040x", m.slots[36])
	c := &domain.CurveCryptoState{Gamma: domain.Amount(gamma.String()), OutFee: domain.Amount(m.slots[18].String()),
		FeeGamma: domain.Amount(m.slots[11].String()), AllowedExtraProfit: domain.Amount(m.slots[9].String()),
		AdjustmentStep: domain.Amount(m.slots[13].String()), Invariant: domain.Amount(m.slots[25].String()), PriceScale: domain.Amount(m.slots[1].String()),
		PriceOracle: domain.Amount(m.slots[2].String()), LastPrices: domain.Amount(m.slots[3].String()), XCPProfit: domain.Amount(m.slots[28].String()),
		XCPProfitA: domain.Amount(m.slots[29].String()), VirtualPrice: domain.Amount(m.slots[30].String()), TotalSupply: domain.Amount(m.slots[40].String()),
		AdminReceiverBalance: domain.Amount(m.slots[41].String()), MAHalfTime: m.slots[15].Uint64(), LastPricesTimestamp: m.slots[4].Uint64(),
		NotAdjusted: m.slots[31].Sign() == 1, FutureAGammaTime: m.slots[8].Uint64(), LPToken: m.lp, AdminReceiver: receiver,
		Timestamp: block.TimestampMS / 1000, BlockNumber: block.Number, LPTokenCodeSHA256: domain.CurveCryptoLPCodeSHA256,
		RawBalances: []domain.Amount{domain.Amount(m.rawBalances[0].String()), domain.Amount(m.rawBalances[1].String())}, BlockHash: block.Hash}
	if protocol == "curve-crypto2-ramp" {
		initial := m.slots[5]
		c.Ramp = &domain.CurveCryptoRamp{InitialAmp: domain.Amount(new(big.Int).Rsh(new(big.Int).Set(initial), 128).String()),
			InitialGamma: domain.Amount(new(big.Int).And(new(big.Int).Set(initial), new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 128),
				big.NewInt(1))).String()), InitialTime: m.slots[7].Uint64()}
	}
	adapterVersion := "curve-crypto2-full/d7d04cd9-standard-1"
	if protocol == "curve-crypto2-ramp" {
		adapterVersion = "curve-crypto2-ramp/d7d04cd9-ramp-1"
	}
	return domain.Pool{ChainKey: "evm:31337", PoolID: m.pool, Protocol: protocol, Token0: m.tokens[0], Token1: m.tokens[1], Reserve0: assets[0].Balance,
		Reserve1: assets[1].Balance, FeeNumerator: m.slots[17].Uint64(), FeeDenominator: 10000000000, AdapterVersion: adapterVersion,
		TokenBehavior: "standard", MultiAsset: &domain.MultiAssetState{CurveCrypto: c, CodeSHA256: hex.EncodeToString(ph[:]), Assets: assets,
			Weights: []domain.Amount{}, Amplification: domain.Amount(amp.String()), AdminFee: m.slots[19].Uint64()}}
}

func TestRandomStateCurveCrypto(t *testing.T) {
	t.Parallel()
	a := map[string]any{"blockHash": "0x" + strings.Repeat("b", 64), "requireCanonical": true}
	r := rand.New(rand.NewSource(0x7eedc0de))
	coverage := [6]int{}
	amps, gammas, prices := map[string]struct{}{}, map[string]struct{}{}, map[string]struct{}{}
	notAdjusted := [2]int{}
	futureTimes := map[uint64]struct{}{}
	high64, high128 := 0, 0
	for i := 0; i < 320; i++ {
		m := rscCryptoFixture(t, r)
		rscApplyCryptoBoundary(m, i)
		amps[new(big.Int).Rsh(new(big.Int).Set(m.slots[6]), 128).String()] = struct{}{}
		gammas[new(big.Int).And(new(big.Int).Set(m.slots[6]), new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 128), big.NewInt(1))).String()] = struct{}{}
		prices[m.slots[1].String()] = struct{}{}
		notAdjusted[m.slots[31].Uint64()]++
		futureTimes[m.slots[8].Uint64()] = struct{}{}
		if m.slots[23].BitLen() > 64 {
			high64++
		}
		if m.slots[1].BitLen() > 128 {
			high128++
		}
		coverage[i%6]++
		got, err := rscCryptoAdapter(t, m, a).readCurveCrypto(context.Background(), rscCryptoConfig(m), a, domain.BlockRef{Number: 100,
			Hash: a["blockHash"].(string), TimestampMS: 100000})
		if err != nil {
			t.Fatalf("crypto valid %d: %v", i, err)
		}
		rscAssertCryptoRequested(t, m, false)
		expected := rscCryptoExpected(m, "curve-crypto2-full", a,
			domain.BlockRef{Number: 100, Hash: a["blockHash"].(string), TimestampMS: 100000})
		if !reflect.DeepEqual(got, expected) {
			t.Fatalf("crypto full mismatch %d got=%#v want=%#v", i, got, expected)
		}
	}
	for k, n := range coverage {
		if n < 5 {
			t.Fatalf("crypto boundary %d count=%d", k, n)
		}
	}
	if len(amps) < 50 || len(gammas) < 50 || len(prices) < 50 {
		t.Fatalf("crypto diversity amp=%d gamma=%d price=%d", len(amps), len(gammas), len(prices))
	}
	if notAdjusted[0] < 100 || notAdjusted[1] < 100 {
		t.Fatalf("crypto NotAdjusted coverage=%v", notAdjusted)
	}
	if len(futureTimes) != 2 {
		t.Fatalf("crypto FutureAGammaTime values=%v", futureTimes)
	}
	if high64 < 100 || high128 < 100 {
		t.Fatalf("crypto high-width coverage >2^64=%d >2^128=%d", high64, high128)
	}
}

func TestRandomStateCurveCryptoInvalid(t *testing.T) {
	t.Parallel()
	a := map[string]any{"blockHash": "0x" + strings.Repeat("b", 64), "requireCanonical": true}
	for i := 0; i < 6; i++ {
		m := rscCryptoFixture(t, rand.New(rand.NewSource(int64(8000+i))))
		want := []string{"STABLE_ABI_SIZE", "CURVE_CRYPTO_STORAGE_ABI", "CURVE_CRYPTO_TOKEN_ORDER", "STABLE_CODE_HASH_MISMATCH", "CURVE_CRYPTO_KILLED",
			"CURVE_CRYPTO_CONFIG_FEE"}[i%6]
		switch i % 6 {
		case 0:
			m.shortReturn = true
		case 1:
			m.badStorage = true
		case 2:
			m.swapCoins = true
		case 3:
			m.badCode = true
		case 4:
			m.badKilled = true
		case 5:
			m.badFee = true
		}
		if _, err := rscCryptoAdapter(t, m, a).readCurveCrypto(context.Background(), rscCryptoConfig(m), a, domain.BlockRef{Number: 100,
			Hash: a["blockHash"].(string), TimestampMS: 100000}); err == nil || !strings.Contains(err.Error(), want) {
			t.Fatalf("crypto invalid admitted %d", i)
		}
	}
}

// Exercise all schedule boundary and direction classes with independent packed endpoints.
func TestRandomStateCurveCryptoRampPhases(t *testing.T) {
	t.Parallel()
	a := map[string]any{"blockHash": "0x" + strings.Repeat("b", 64), "requireCanonical": true}
	seed := int64(0x71eedc0)
	classes := [7]int{}
	directions := [2][2]int{}
	for class := 0; class < 7; class++ {
		for i := 0; i < 45; i++ {
			r := rand.New(rand.NewSource(seed + int64(class*100+i)))
			m := rscCryptoFixture(t, r)
			initialAmp := uint64(4000 + r.Uint64()%3_999_996_001)
			initialGamma := uint64(10_000_000_000 + r.Uint64()%19_999_990_000_000_001)
			currentAmp := initialAmp
			currentGamma := initialGamma
			if i%2 == 0 {
				if initialAmp < 4_000_000_000 {
					currentAmp = initialAmp + 1 + r.Uint64()%(4_000_000_000-initialAmp)
				} else {
					currentAmp = initialAmp - 1
				}
				directions[0][0]++
			} else {
				if initialAmp > 4000 {
					currentAmp = initialAmp - 1 - r.Uint64()%(initialAmp-4000)
				} else {
					currentAmp = initialAmp + 1
				}
				directions[0][1]++
			}
			if i%2 == 0 {
				if initialGamma < 20_000_000_000_000_000 {
					currentGamma = initialGamma + 1 + r.Uint64()%(20_000_000_000_000_000-initialGamma)
				} else {
					currentGamma = initialGamma - 1
				}
				directions[1][0]++
			} else {
				if initialGamma > 10_000_000_000 {
					currentGamma = initialGamma - 1 - r.Uint64()%(initialGamma-10_000_000_000)
				} else {
					currentGamma = initialGamma + 1
				}
				directions[1][1]++
			}
			m.slots[5] = new(big.Int).Or(new(big.Int).Lsh(new(big.Int).SetUint64(initialAmp), 128), new(big.Int).SetUint64(initialGamma))
			m.slots[6] = new(big.Int).Or(new(big.Int).Lsh(new(big.Int).SetUint64(currentAmp), 128), new(big.Int).SetUint64(currentGamma))
			m.slots[7] = big.NewInt(20 + int64(i))
			switch class {
			case 0: // not started
				m.slots[8] = big.NewInt(0)
			case 1: // in progress
				m.slots[8] = big.NewInt(80)
			case 2: // exactly initial time
				m.slots[7] = big.NewInt(100)
				m.slots[8] = big.NewInt(100)
			case 3: // exactly future time
				m.slots[7] = big.NewInt(20)
				m.slots[8] = big.NewInt(100)
			case 4: // ended
				m.slots[7] = big.NewInt(20)
				m.slots[8] = big.NewInt(20)
			case 5: // long future
				m.slots[7] = big.NewInt(20)
				m.slots[8] = big.NewInt(200)
			case 6: // no future endpoint
				m.slots[8] = big.NewInt(1)
			}
			classes[class]++
			cfg := rscCryptoConfig(m)
			cfg.Protocol = "curve-crypto2-ramp"
			block := domain.BlockRef{Number: 100, Hash: a["blockHash"].(string), TimestampMS: 100000}
			got, err := rscCryptoAdapter(t, m, a).readCurveCrypto(context.Background(), cfg, a, block)
			if err != nil {
				t.Fatalf("ramp class %d sample %d: %v", class, i, err)
			}
			rscAssertCryptoRequested(t, m, true)
			want := rscCryptoExpected(m, "curve-crypto2-ramp", a, block)
			if !reflect.DeepEqual(got, want) {
				t.Fatalf("ramp class %d sample %d full Pool mismatch", class, i)
			}
		}
	}
	for class, count := range classes {
		if count < 43 {
			t.Fatalf("ramp class %d count=%d", class, count)
		}
	}
	for parameter := range directions {
		for direction, count := range directions[parameter] {
			if count < 43 {
				t.Fatalf("ramp parameter %d direction %d count=%d", parameter, direction, count)
			}
		}
	}
}
