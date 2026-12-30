package evm

// This file uses a deliberately small JSON-RPC RoundTripper. It keeps the
// encoder independent from the production ABI helpers and makes every request
// inspectable without binding a TCP port.

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"golang.org/x/crypto/sha3"
	"io"
	"math/big"
	"math/rand"
	"net/http"
	"reflect"
	"strings"
	"testing"
	"time"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

const rscPool = "0x0000000000000000000000000000000000000050"

func rscAddress(i int) string   { return fmt.Sprintf("0x%040x", i) }
func rscWord(v *big.Int) string { return fmt.Sprintf("%064x", v) }
func rscSelector(signature string) string {
	h := sha3.NewLegacyKeccak256()
	_, _ = h.Write([]byte(signature))
	return "0x" + hex.EncodeToString(h.Sum(nil)[:4])
}
func rscABIWord(v *big.Int) []byte {
	b := make([]byte, 32)
	v.FillBytes(b)
	return b
}

type rscStableModel struct {
	code, tokenCode []byte
	tokens          [4]string
	balances        [4]*big.Int
	rates           [4]*big.Int
	amp, fee        *big.Int
	admin           *big.Int
	storageBroken   bool
	coinSwap        bool
	wrongAnchor     bool
	truncated       bool
	badCode         bool
	badAdmin        bool
	badFee          bool
	multiN          int
	seen            map[string]bool
	required        map[string]bool
}

type rscRoundTripper struct {
	t      *testing.T
	model  *rscStableModel
	anchor map[string]any
}

func (r rscRoundTripper) RoundTrip(req *http.Request) (*http.Response, error) {
	body, err := io.ReadAll(req.Body)
	if err != nil {
		return nil, err
	}
	var q struct {
		ID     json.RawMessage   `json:"id"`
		Method string            `json:"method"`
		Params []json.RawMessage `json:"params"`
	}
	if err := json.Unmarshal(body, &q); err != nil {
		r.t.Fatalf("bad rpc request: %v", err)
	}
	if len(q.Params) < 2 {
		r.t.Fatalf("missing anchored params for %s", q.Method)
	}
	if r.model.seen == nil {
		r.model.seen = map[string]bool{}
	}
	var target, data string
	if q.Method == "eth_getCode" {
		_ = json.Unmarshal(q.Params[0], &target)
		r.model.seen["code:"+target] = true
	} else if q.Method == "eth_getStorageAt" {
		var slot string
		_ = json.Unmarshal(q.Params[0], &target)
		_ = json.Unmarshal(q.Params[1], &slot)
		r.model.seen["storage:"+slot] = true
	} else if q.Method == "eth_call" {
		var call map[string]string
		_ = json.Unmarshal(q.Params[0], &call)
		target, data = call["to"], call["data"]
		r.model.seen["call:"+target+":"+data] = true
	}
	var got map[string]any
	if err := json.Unmarshal(q.Params[len(q.Params)-1], &got); err != nil {
		r.t.Fatalf("bad anchor: %v", err)
	}
	if !reflect.DeepEqual(got, r.anchor) && !r.model.wrongAnchor {
		r.t.Fatalf("anchor changed: %#v", got)
	}
	if r.model.wrongAnchor && reflect.DeepEqual(got, r.anchor) {
		r.t.Fatalf("negative anchor case unexpectedly used fixed anchor")
	}

	result := "0x"
	word := func(v *big.Int) string { return "0x" + rscWord(v) }
	addressWord := func(a string) string { return "0x" + strings.Repeat("0", 24) + a[2:] }
	sel := ""
	to := ""
	if q.Method == "eth_call" {
		var call map[string]string
		_ = json.Unmarshal(q.Params[0], &call)
		to, sel = call["to"], call["data"][:10]
	}
	switch q.Method {
	case "eth_getCode":
		var addr string
		_ = json.Unmarshal(q.Params[0], &addr)
		code := r.model.tokenCode
		if addr == rscPool {
			code = r.model.code
		} else if addr != r.model.tokens[0] && addr != r.model.tokens[1] && addr != r.model.tokens[2] && addr != r.model.tokens[3] {
			r.t.Fatalf("unexpected stable code target %s", addr)
		}
		if r.model.badCode && addr == rscPool {
			code = []byte{1, 2, 3}
		}
		result = "0x" + hex.EncodeToString(code)
	case "eth_getStorageAt":
		var slot string
		_ = json.Unmarshal(q.Params[1], &slot)
		if r.model.storageBroken {
			result = "0x01"
			break
		}
		var n uint64
		_, _ = fmt.Sscanf(slot, "0x%x", &n)
		if r.model.multiN > 0 {
			base := uint64(2*r.model.multiN + 7)
			if n >= base && n < base+uint64(r.model.multiN) {
				result = word(r.model.rates[n-base])
			} else {
				r.t.Fatalf("unexpected stable storage slot %d", n)
			}
		} else if n == 11 || n == 12 {
			result = word(r.model.rates[n-11])
		} else {
			r.t.Fatalf("unexpected stable storage slot %d", n)
		}
	case "eth_call":
		switch sel {
		case rscSelector("coins(uint256)"):
			var i uint64
			_, _ = fmt.Sscanf(callDataArg(q.Params[0]), "%x", &i)
			if r.model.coinSwap {
				if i < 2 {
					i = 1 - i
				} else {
					i = 0
				}
			}
			result = addressWord(r.model.tokens[i])
		case rscSelector("balances(uint256)"):
			var i uint64
			_, _ = fmt.Sscanf(callDataArg(q.Params[0]), "%x", &i)
			result = word(r.model.balances[i])
		case rscSelector("fee()"):
			v := r.model.fee
			if r.model.badFee {
				v = big.NewInt(2000000000000000000)
			}
			result = word(v)
		case rscSelector("A_precise()"):
			result = word(r.model.amp)
		case rscSelector("admin_fee()"):
			v := r.model.admin
			if r.model.badAdmin {
				v = new(big.Int).Lsh(big.NewInt(1), 65)
			}
			result = word(v)
		case rscSelector("decimals()"):
			result = word(big.NewInt(18))
		default:
			r.t.Fatalf("unexpected selector to=%s selector=%s", to, sel)
		}
		if r.model.truncated {
			result = result[:len(result)-2]
		}
	default:
		r.t.Fatalf("unexpected rpc method %s", q.Method)
	}
	resp := map[string]any{"jsonrpc": "2.0", "id": json.RawMessage(q.ID), "result": result}
	out, _ := json.Marshal(resp)
	return &http.Response{StatusCode: 200, Header: make(http.Header), Body: io.NopCloser(bytes.NewReader(out))}, nil
}

func rscAssertStableRequested(t *testing.T, m *rscStableModel) {
	t.Helper()
	for key := range m.required {
		if !m.seen[key] {
			t.Fatalf("declared stable reply was not requested: %s", key)
		}
	}
	if !m.seen["code:"+rscPool] {
		t.Fatalf("declared stable reply was not requested: code:%s", rscPool)
	}
	n := m.multiN
	if n == 0 {
		n = 2
	}
	for i := 0; i < n; i++ {
		coin := fmt.Sprintf("call:%s:%s%064x", rscPool, rscSelector("coins(uint256)"), i)
		balance := fmt.Sprintf("call:%s:%s%064x", rscPool, rscSelector("balances(uint256)"), i)
		if !m.seen[coin] || !m.seen[balance] {
			t.Fatalf("declared stable call was not requested: coin=%t balance=%t index=%d", m.seen[coin], m.seen[balance], i)
		}
	}
	if m.multiN == 0 {
		for _, slot := range []string{"storage:0xb", "storage:0xc"} {
			if !m.seen[slot] {
				t.Fatalf("declared stable reply was not requested: %s", slot)
			}
		}
	} else {
		for i := 0; i < m.multiN; i++ {
			slot := fmt.Sprintf("storage:0x%x", 2*m.multiN+7+i)
			if !m.seen[slot] {
				t.Fatalf("declared stable reply was not requested: %s", slot)
			}
		}
	}
}

func callDataArg(raw json.RawMessage) string {
	var call map[string]string
	_ = json.Unmarshal(raw, &call)
	if len(call["data"]) < 74 {
		return "0"
	}
	return call["data"][10:]
}

func rscStableAdapter(t *testing.T, m *rscStableModel, anchor map[string]any) *Adapter {
	m.seen = map[string]bool{}
	m.required = map[string]bool{}
	m.required["code:"+rscPool] = true
	for i := 0; i < 2; i++ {
		m.required[fmt.Sprintf("call:%s:%s%064x", rscPool, rscSelector("coins(uint256)"), i)] = true
		m.required[fmt.Sprintf("call:%s:%s%064x", rscPool, rscSelector("balances(uint256)"), i)] = true
	}
	m.required["call:"+rscPool+":"+rscSelector("fee()")] = true
	m.required["call:"+rscPool+":"+rscSelector("A_precise()")] = true
	m.required["call:"+rscPool+":"+rscSelector("admin_fee()")] = true
	c := rpc.New([]string{"memory://rsc"}, time.Second, 1<<20)
	c.HTTP.Transport = rscRoundTripper{t: t, model: m, anchor: anchor}
	return &Adapter{Client: c, Chain: config.Chain{Key: "evm:31337"}}
}

func rscStableConfig(m *rscStableModel) config.PoolConfig {
	m.multiN = 2
	h := sha256.Sum256(m.code)
	return config.PoolConfig{ID: rscPool, Protocol: "curve-plain2-basic", Token0: m.tokens[0], Token1: m.tokens[1], FeeNumerator: uint64(m.fee.Uint64()),
		FeeDenominator: 10000000000, Stable: &config.StablePoolConfig{ExpectedCodeSHA256: hex.EncodeToString(h[:])}, MultiAsset: nil}
}

func rscMultiConfig(m *rscStableModel) config.PoolConfig {
	m.multiN = 3
	h := sha256.Sum256(m.code)
	tht := sha256.Sum256(m.tokenCode)
	return config.PoolConfig{ID: rscPool, Protocol: "curve-plain3-basic", Token0: m.tokens[0], Token1: m.tokens[1], FeeNumerator: uint64(m.fee.Uint64()),
		FeeDenominator: 10000000000, MultiAsset: &config.MultiAssetConfig{ExpectedCodeSHA256: hex.EncodeToString(h[:]), TokenPolicy: "standard-no-bpt",
			Tokens: []config.MultiTokenConfig{{Token: m.tokens[0], ExpectedCodeSHA256: hex.EncodeToString(tht[:])}, {Token: m.tokens[1],
				ExpectedCodeSHA256: hex.EncodeToString(tht[:])}, {Token: m.tokens[2], ExpectedCodeSHA256: hex.EncodeToString(tht[:])}}}}
}

func rscMulti4Config(m *rscStableModel) config.PoolConfig {
	m.multiN = 4
	h := sha256.Sum256(m.code)
	tht := sha256.Sum256(m.tokenCode)
	tokens := make([]config.MultiTokenConfig, 4)
	for i := range tokens {
		tokens[i] = config.MultiTokenConfig{Token: m.tokens[i], ExpectedCodeSHA256: hex.EncodeToString(tht[:])}
	}
	return config.PoolConfig{ID: rscPool, Protocol: "curve-plain4-basic", Token0: m.tokens[0], Token1: m.tokens[1],
		FeeNumerator: m.fee.Uint64(), FeeDenominator: 10000000000,
		MultiAsset: &config.MultiAssetConfig{ExpectedCodeSHA256: hex.EncodeToString(h[:]), TokenPolicy: "standard-no-bpt", Tokens: tokens}}
}

func rscModel(r *rand.Rand) *rscStableModel {
	m := &rscStableModel{code: []byte{0x60, 0x01, 0x55}, tokenCode: []byte{0x60, 0x02, 0x55}, tokens: [4]string{rscAddress(1), rscAddress(2),
		rscAddress(3), rscAddress(4)}, admin: big.NewInt(5000000000)}
	for i := range m.balances {
		m.balances[i] = new(big.Int).SetUint64(r.Uint64())
		m.rates[i] = new(big.Int).Exp(big.NewInt(10), big.NewInt(int64(18+r.Intn(19))), nil)
	}
	m.amp = new(big.Int).SetUint64(uint64(100 + r.Int63n(99999900)))
	m.fee = new(big.Int).SetUint64(uint64(4000000 + r.Int63n(96000001)))
	return m
}

func rscApplyStableBoundary(m *rscStableModel, i int) {
	switch i % 8 {
	case 0:
		m.balances[0] = big.NewInt(0)
	case 1:
		m.balances[0] = big.NewInt(1)
	case 2:
		m.balances[0] = new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 112), big.NewInt(1))
	case 3:
		m.balances[0] = new(big.Int).Lsh(big.NewInt(1), 255)
	case 4:
		m.amp = big.NewInt(100)
	case 5:
		m.amp = big.NewInt(99999999)
	case 6:
		m.fee = big.NewInt(4000000)
	case 7:
		m.fee = big.NewInt(100000000)
	}
}

func TestRandomStateCurveStable(t *testing.T) {
	t.Parallel()
	anchor := map[string]any{"blockHash": "0x" + strings.Repeat("a", 64), "requireCanonical": true}
	r := rand.New(rand.NewSource(0x5eedc0de))
	coverage := [8]int{}
	balances, rates, amps, fees := map[string]struct{}{}, map[string]struct{}{}, map[string]struct{}{}, map[string]struct{}{}
	for i := 0; i < 320; i++ {
		m := rscModel(r)
		rscApplyStableBoundary(m, i)
		coverage[i%8]++
		p := rscStableConfig(m)
		adapter := rscStableAdapter(t, m, anchor)
		got, err := adapter.readStable(context.Background(), p, anchor)
		if err != nil {
			t.Fatalf("valid sample %d: %v", i, err)
		}
		rscAssertStableRequested(t, m)
		balances[m.balances[0].String()] = struct{}{}
		rates[m.rates[0].String()] = struct{}{}
		amps[m.amp.String()] = struct{}{}
		fees[m.fee.String()] = struct{}{}
		h := sha256.Sum256(m.code)
		expected := domain.Pool{Stable: &domain.StableState{CodeSHA256: hex.EncodeToString(h[:]), Rate0: domain.Amount(m.rates[0].String()),
			Rate1: domain.Amount(m.rates[1].String()), Amplification: domain.Amount(m.amp.String()), AdminFee: m.admin.Uint64(), MaxIterations: 255},
			ChainKey: "evm:31337", PoolID: rscPool, Protocol: "curve-plain2-basic", Token0: m.tokens[0], Token1: m.tokens[1],
			Reserve0: domain.Amount(m.balances[0].String()), Reserve1: domain.Amount(m.balances[1].String()), FeeNumerator: m.fee.Uint64(),
			FeeDenominator: 10000000000, AdapterVersion: "curve-plain2-basic/factory-5", TokenBehavior: "standard"}
		if !reflect.DeepEqual(got, expected) {
			t.Fatalf("sample %d full mismatch: got=%#v want=%#v", i, got, expected)
		}
	}
	for k, n := range coverage {
		if n < 5 {
			t.Fatalf("stable boundary %d count=%d", k, n)
		}
	}
	for name, count := range map[string]int{"balance": len(balances), "amp": len(amps), "fee": len(fees)} {
		if count < 50 {
			t.Fatalf("stable %s diversity=%d", name, count)
		}
	}
	if len(rates) < 19 { // Curve plain rates are restricted to 10^18..10^36.
		t.Fatalf("stable rate diversity=%d", len(rates))
	}
}

func TestRandomStateCurveStableInvalid(t *testing.T) {
	t.Parallel()
	anchor := map[string]any{"blockHash": "0x" + strings.Repeat("a", 64), "requireCanonical": true}
	for i := 0; i < 6; i++ {
		m := rscModel(rand.New(rand.NewSource(int64(1000 + i))))
		want := []string{"STABLE_ABI_SIZE", "CURVE_RATE_STORAGE_WIDTH", "STABLE_TOKEN_IDENTITY", "STABLE_CODE_HASH_MISMATCH", "CURVE_ADMIN_FEE",
			"STABLE_FEE_RANGE"}[i%6]
		switch i % 6 {
		case 0:
			m.truncated = true
		case 1:
			m.storageBroken = true
		case 2:
			m.coinSwap = true
		case 3:
			m.badCode = true
		case 4:
			m.badAdmin = true
		case 5:
			m.badFee = true
		}
		p := rscStableConfig(m)
		if _, err := rscStableAdapter(t, m, anchor).readStable(context.Background(), p, anchor); err == nil || !strings.Contains(err.Error(), want) {
			t.Fatalf("invalid sample %d admitted", i)
		}
	}
}

func TestRandomStateCurveStableAdminFeeDomain(t *testing.T) {
	t.Parallel()
	anchor := map[string]any{"blockHash": "0x" + strings.Repeat("a", 64), "requireCanonical": true}
	m := rscModel(rand.New(rand.NewSource(0x5eedc0df)))
	m.admin = big.NewInt(1)
	if _, err := rscStableAdapter(t, m, anchor).readStable(context.Background(), rscStableConfig(m),
		anchor); err == nil || !strings.Contains(err.Error(), "CURVE_STATE_PARAMETERS") {
		t.Fatalf("non-constant curve admin fee was accepted: %v", err)
	}
}

func TestRandomStateCurveBoundaryValues(t *testing.T) {
	t.Parallel()
	a := map[string]any{"blockHash": "0x" + strings.Repeat("a", 64), "requireCanonical": true}
	boundaries := []*big.Int{big.NewInt(0), big.NewInt(1), new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 112), big.NewInt(1)),
		new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 256), big.NewInt(1)), new(big.Int).Lsh(big.NewInt(1), 255)}
	for i, v := range boundaries {
		m := rscModel(rand.New(rand.NewSource(int64(0xabc000 + i))))
		m.balances[0] = new(big.Int).Set(v)
		m.balances[1] = new(big.Int).Add(new(big.Int).Set(v), big.NewInt(2))
		if m.balances[1].BitLen() > 256 {
			m.balances[1] = new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 256), big.NewInt(2))
		}
		if _, err := rscStableAdapter(t, m, a).readStable(context.Background(), rscStableConfig(m), a); err != nil {
			t.Fatalf("stable boundary %d: %v", i, err)
		}
	}
	for i, v := range []*big.Int{big.NewInt(4000), big.NewInt(4001), big.NewInt(4000000000), big.NewInt(4000000000), big.NewInt(4000000000)} {
		m := rscCryptoFixture(t, rand.New(rand.NewSource(int64(0xabd000+i))))
		gamma := []*big.Int{big.NewInt(10000000000), big.NewInt(10000000001), big.NewInt(20000000000000000), big.NewInt(10000000000),
			big.NewInt(20000000000000000)}[i]
		m.slots[6] = new(big.Int).Lsh(new(big.Int).Set(v), 128)
		m.slots[6].Or(m.slots[6], gamma)
		if _, err := rscCryptoAdapter(t, m, map[string]any{"blockHash": "0x" + strings.Repeat("b", 64),
			"requireCanonical": true}).readCurveCrypto(context.Background(), rscCryptoConfig(m), map[string]any{"blockHash": "0x" + strings.Repeat("b", 64),
			"requireCanonical": true}, domain.BlockRef{Number: 100, Hash: "0x" + strings.Repeat("b", 64), TimestampMS: 100000}); err != nil {
			t.Fatalf("crypto packed boundary %d: %v", i, err)
		}
	}
}

func TestRandomStateCurvePlainMultiAsset(t *testing.T) {
	t.Parallel()
	anchor := map[string]any{"blockHash": "0x" + strings.Repeat("a", 64), "requireCanonical": true}
	r := rand.New(rand.NewSource(0x6eedc0de))
	coverage := [8]int{}
	balances, rates, amps, fees := map[string]struct{}{}, map[string]struct{}{}, map[string]struct{}{}, map[string]struct{}{}
	for i := 0; i < 320; i++ {
		m := rscModel(r)
		rscApplyStableBoundary(m, i)
		coverage[i%8]++
		if i%8 == 0 {
			m.balances[0] = big.NewInt(1)
		}
		adapter := rscStableAdapter(t, m, anchor)
		got, err := adapter.readMultiAsset(context.Background(), rscMultiConfig(m), anchor, domain.BlockRef{Number: 100, Hash: anchor["blockHash"].(string),
			TimestampMS: 100000})
		if err != nil {
			t.Fatalf("valid multi sample %d: %v", i, err)
		}
		rscAssertStableRequested(t, m)
		balances[m.balances[0].String()] = struct{}{}
		rates[m.rates[0].String()] = struct{}{}
		amps[m.amp.String()] = struct{}{}
		fees[m.fee.String()] = struct{}{}
		h := sha256.Sum256(m.code)
		th := sha256.Sum256(m.tokenCode)
		assets := make([]domain.MultiAsset, 3)
		for j := range assets {
			assets[j] = domain.MultiAsset{Token: m.tokens[j], Balance: domain.Amount(m.balances[j].String()), Scaling: domain.Amount(m.rates[j].String()),
				CodeSHA256: hex.EncodeToString(th[:])}
		}
		expected := domain.Pool{ChainKey: "evm:31337", PoolID: rscPool, Protocol: "curve-plain3-basic", Token0: m.tokens[0], Token1: m.tokens[1],
			Reserve0: assets[0].Balance, Reserve1: assets[1].Balance, FeeNumerator: m.fee.Uint64(), FeeDenominator: 10000000000,
			AdapterVersion: "curve-plain3-basic/factory-1", TokenBehavior: "standard", MultiAsset: &domain.MultiAssetState{CodeSHA256: hex.EncodeToString(h[:]),
				Assets: assets, Weights: []domain.Amount{}, Amplification: domain.Amount(m.amp.String()), AdminFee: m.admin.Uint64()}}
		if !reflect.DeepEqual(got, expected) {
			t.Fatalf("multi full mismatch %d got=%#v want=%#v", i, got, expected)
		}
	}
	for k, n := range coverage {
		if n < 5 {
			t.Fatalf("plain boundary %d count=%d", k, n)
		}
	}
	for name, count := range map[string]int{"balance": len(balances), "amp": len(amps), "fee": len(fees)} {
		if count < 50 {
			t.Fatalf("plain3 %s diversity=%d", name, count)
		}
	}
	if len(rates) < 19 { // Multi-asset plain rates use the same 19 legal powers of ten.
		t.Fatalf("plain3 rate diversity=%d", len(rates))
	}
	// domain.validateMultiAsset requires AdminFee == 5000000000.
}

func TestRandomStateCurvePlainMultiAssetInvalid(t *testing.T) {
	t.Parallel()
	anchor := map[string]any{"blockHash": "0x" + strings.Repeat("a", 64), "requireCanonical": true}
	for i := 0; i < 6; i++ {
		m := rscModel(rand.New(rand.NewSource(int64(2000 + i))))
		want := []string{"STABLE_ABI_SIZE", "MULTI_ASSET_RPC_STATE", "MULTI_ASSET_RPC_STATE", "STABLE_CODE_HASH_MISMATCH", "MULTI_ASSET_RPC_STATE",
			"MULTI_ASSET_RPC_STATE"}[i%6]
		switch i % 6 {
		case 0:
			m.truncated = true
		case 1:
			m.storageBroken = true
		case 2:
			m.coinSwap = true
		case 3:
			m.badCode = true
		case 4:
			m.badAdmin = true
		case 5:
			// Plain multi-asset validates admin_fee width after reading it.
			// A 65-bit value is an independent malformed return that cannot
			// satisfy the uint64 production guard.
			m.badAdmin = true
		}
		if _, err := rscStableAdapter(t, m, anchor).readMultiAsset(context.Background(), rscMultiConfig(m), anchor, domain.BlockRef{Number: 100,
			Hash: anchor["blockHash"].(string), TimestampMS: 100000}); err == nil || !strings.Contains(err.Error(), want) {
			t.Fatalf("invalid multi sample %d admitted", i)
		}
	}
}

func TestRandomStateCurvePlain4Asset(t *testing.T) {
	t.Parallel()
	anchor := map[string]any{"blockHash": "0x" + strings.Repeat("d", 64), "requireCanonical": true}
	r := rand.New(rand.NewSource(0x64eedc0de))
	seen := make(map[string]struct{})
	for i := 0; i < 320; i++ {
		m := rscModel(r)
		m.balances[0] = new(big.Int).Add(m.balances[0], big.NewInt(1))
		adapter := rscStableAdapter(t, m, anchor)
		got, err := adapter.readMultiAsset(context.Background(), rscMulti4Config(m), anchor,
			domain.BlockRef{Number: uint64(100 + i), Hash: anchor["blockHash"].(string), TimestampMS: 100000})
		if err != nil {
			t.Fatalf("plain4 sample %d: %v", i, err)
		}
		rscAssertStableRequested(t, m)
		seen[m.balances[0].String()] = struct{}{}
		h := sha256.Sum256(m.code)
		th := sha256.Sum256(m.tokenCode)
		assets := make([]domain.MultiAsset, 4)
		for j := range assets {
			assets[j] = domain.MultiAsset{Token: m.tokens[j], Balance: domain.Amount(m.balances[j].String()), Scaling: domain.Amount(m.rates[j].String()),
				CodeSHA256: hex.EncodeToString(th[:])}
		}
		want := domain.Pool{ChainKey: "evm:31337", PoolID: rscPool, Protocol: "curve-plain4-basic", Token0: m.tokens[0], Token1: m.tokens[1],
			Reserve0: assets[0].Balance, Reserve1: assets[1].Balance, FeeNumerator: m.fee.Uint64(), FeeDenominator: 10000000000,
			AdapterVersion: "curve-plain4-basic/factory-1", TokenBehavior: "standard",
			MultiAsset: &domain.MultiAssetState{CodeSHA256: hex.EncodeToString(h[:]), Assets: assets, Weights: []domain.Amount{},
				Amplification: domain.Amount(m.amp.String()), AdminFee: m.admin.Uint64()}}
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("plain4 sample %d full Pool mismatch", i)
		}
	}
	if len(seen) < 50 {
		t.Fatalf("plain4 balance diversity=%d", len(seen))
	}
}
