package evm

import (
	"bytes"
	"compress/gzip"
	"context"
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
	rscMetaSourceOnce sync.Once
	rscMetaSourceCode map[string][]byte
	rscMetaSourceErr  error
)

func rscMetaUnderlyingCodes() (map[string][]byte, error) {
	rscMetaSourceOnce.Do(func() {
		f, err := os.Open("../../../test/contracts/curve-meta-underlying-source.json.gz")
		if err != nil {
			rscMetaSourceErr = err
			return
		}
		defer f.Close()
		gz, err := gzip.NewReader(f)
		if err != nil {
			rscMetaSourceErr = err
			return
		}
		defer gz.Close()
		var source struct {
			Codes map[string]string `json:"codes"`
		}
		if err := json.NewDecoder(gz).Decode(&source); err != nil {
			rscMetaSourceErr = err
			return
		}
		rscMetaSourceCode = make(map[string][]byte, len(source.Codes))
		for address, code := range source.Codes {
			b, err := hex.DecodeString(strings.TrimPrefix(code, "0x"))
			if err != nil {
				rscMetaSourceErr = err
				return
			}
			rscMetaSourceCode[address] = b
		}
	})
	if rscMetaSourceErr != nil {
		return nil, rscMetaSourceErr
	}
	out := make(map[string][]byte, len(rscMetaSourceCode))
	for address, code := range rscMetaSourceCode {
		out[address] = append([]byte(nil), code...)
	}
	return out, nil
}

type rscMetaModel struct {
	cfg                                     config.PoolConfig
	pool                                    domain.Pool
	code                                    map[string][]byte
	balances, admins                        [2]*big.Int
	amp, fee, vp                            *big.Int
	bad                                     int
	anchor                                  map[string]any
	baseBalances, baseAdmins                [3]*big.Int
	baseAmp, baseFee, baseAdmin, baseSupply *big.Int
	chainKey                                string
	seen                                    map[string]bool
}
type rscMetaRoundTripper struct {
	t *testing.T
	m *rscMetaModel
}

func (r rscMetaRoundTripper) RoundTrip(req *http.Request) (*http.Response, error) {
	body, _ := io.ReadAll(req.Body)
	var q struct {
		ID     json.RawMessage   `json:"id"`
		Method string            `json:"method"`
		Params []json.RawMessage `json:"params"`
	}
	if json.Unmarshal(body, &q) != nil || len(q.Params) < 2 {
		r.t.Fatalf("bad meta rpc")
	}
	if r.m.seen == nil {
		r.m.seen = map[string]bool{}
	}
	if q.Method == "eth_getCode" {
		var to string
		_ = json.Unmarshal(q.Params[0], &to)
		r.m.seen["code:"+to] = true
	} else if q.Method == "eth_getStorageAt" {
		var to, slot string
		_ = json.Unmarshal(q.Params[0], &to)
		_ = json.Unmarshal(q.Params[1], &slot)
		r.m.seen["storage:"+to+":"+slot] = true
	} else if q.Method == "eth_call" {
		var call map[string]string
		_ = json.Unmarshal(q.Params[0], &call)
		r.m.seen["call:"+call["to"]+":"+call["data"]] = true
	}
	var a map[string]any
	_ = json.Unmarshal(q.Params[len(q.Params)-1], &a)
	if !reflect.DeepEqual(a, r.m.anchor) {
		r.t.Fatalf("meta anchor mismatch")
	}
	word := func(v *big.Int) string { return "0x" + rscWord(v) }
	aw := func(s string) string { return "0x" + strings.Repeat("0", 24) + s[2:] }
	out := "0x"
	switch q.Method {
	case "eth_getCode":
		var to string
		_ = json.Unmarshal(q.Params[0], &to)
		if c, ok := r.m.code[to]; ok {
			if r.m.bad == 4 {
				out = "0x6001"
				break
			}
			out = "0x" + hex.EncodeToString(c)
		} else {
			r.t.Fatalf("unknown meta code %s", to)
		}
	case "eth_getStorageAt":
		var target, slot string
		_ = json.Unmarshal(q.Params[0], &target)
		_ = json.Unmarshal(q.Params[1], &slot)
		if target == domain.CurveMetaBasePool && slot == "0x5" {
			out = aw(domain.CurveMetaBaseLP)
		} else if target == domain.CurveMetaBasePool && slot == "0xf" {
			out = word(big.NewInt(0))
		} else if r.m.bad == 1 {
			out = "0x01"
		} else if target == r.m.pool.PoolID && slot == "0xb" {
			out = word(r.m.pool.MultiAsset.Assets[0].Scaling.Big())
		} else {
			r.t.Fatalf("unexpected meta storage target=%s slot=%s", target, slot)
		}
	case "eth_call":
		var c map[string]string
		_ = json.Unmarshal(q.Params[0], &c)
		d := c["data"]
		sel := d[:10]
		switch sel {
		case "0xbb7b8b80":
			if c["to"] == domain.CurveMetaBasePool {
				out = word(r.m.vp)
			} else {
				out = word(r.m.vp)
			}
		case "0xc6610657":
			i := 0
			_, _ = fmt.Sscanf(d[len(d)-64:], "%x", &i)
			if r.m.bad == 2 {
				i = 1 - i
			}
			baseCoins := []string{"0x6b175474e89094c44da98b954eedeac495271d0f", "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48",
				"0xdac17f958d2ee523a2206206994597c13d831ec7"}
			if c["to"] == domain.CurveMetaBasePool && i < 3 {
				out = aw(baseCoins[i])
			} else {
				out = aw(r.m.pool.MultiAsset.Assets[i].Token)
			}
		case "0x4903b0d1":
			i := 0
			_, _ = fmt.Sscanf(d[len(d)-64:], "%x", &i)
			if c["to"] == domain.CurveMetaBasePool {
				out = word(r.m.baseBalances[i])
			} else {
				out = word(r.m.balances[i])
			}
		case "0xe2e7d264":
			i := 0
			_, _ = fmt.Sscanf(d[len(d)-64:], "%x", &i)
			if c["to"] == domain.CurveMetaBasePool {
				out = word(r.m.baseAdmins[i])
			} else {
				out = word(r.m.admins[i])
			}
		case "0x313ce567":
			d := uint64(18)
			if r.m.pool.MultiAsset.Assets[0].Token == c["to"] {
				sc := r.m.pool.MultiAsset.Assets[0].Scaling.Big()
				for x := uint64(0); x <= 18; x++ {
					if new(big.Int).Exp(big.NewInt(10), big.NewInt(int64(36-x)), nil).Cmp(sc) == 0 {
						d = x
						break
					}
				}
			}
			out = word(new(big.Int).SetUint64(d))
		case "0x70a08231":
			i := 0
			if c["to"] == r.m.pool.MultiAsset.Assets[1].Token {
				i = 1
			}
			out = word(new(big.Int).Add(new(big.Int).Set(r.m.balances[i]), r.m.admins[i]))
		case "0x18160ddd":
			if c["to"] == domain.CurveMetaBaseLP {
				out = word(r.m.baseSupply)
			} else {
				out = word(big.NewInt(1))
			}
		case "0x76a2f0f0":
			if c["to"] == domain.CurveMetaBasePool {
				out = word(r.m.baseAmp)
			} else if r.m.bad == 5 {
				out = word(big.NewInt(1))
			} else {
				out = word(r.m.amp)
			}
		case "0xddca3f43":
			if c["to"] == domain.CurveMetaBasePool {
				out = word(r.m.baseFee)
			} else if r.m.bad == 3 {
				out = word(big.NewInt(1))
			} else {
				out = word(r.m.fee)
			}
		case "0xfee3f7f9":
			if c["to"] == domain.CurveMetaBasePool {
				out = word(r.m.baseAdmin)
			} else {
				out = word(big.NewInt(5000000000))
			}
		case "0xf446c1d0":
			out = word(r.m.baseAmp)
		default:
			r.t.Fatalf("unexpected meta selector %s", sel)
		}
	}
	b, _ := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": json.RawMessage(q.ID), "result": out})
	return &http.Response{StatusCode: 200, Header: make(http.Header), Body: io.NopCloser(bytes.NewReader(b))}, nil
}
func rscMetaFixture(t *testing.T, r *rand.Rand) *rscMetaModel {
	raw, e := os.ReadFile("../../../test/contracts/curve-meta-service.json")
	if e != nil {
		t.Fatal(e)
	}
	var f struct {
		Cases []struct {
			Name   string            `json:"name"`
			Pool   domain.Pool       `json:"pool"`
			Config config.PoolConfig `json:"config"`
		}
	}
	_ = json.Unmarshal(raw, &f)
	var c struct {
		Name   string
		Pool   domain.Pool
		Config config.PoolConfig
	}
	for _, x := range f.Cases {
		if x.Pool.MultiAsset != nil && x.Pool.MultiAsset.CurveMeta != nil {
			c.Name = x.Name
			c.Pool = x.Pool
			c.Config = x.Config
			break
		}
	}
	corpus, _ := os.ReadFile("../../../test/contracts/curve-meta-runtime.json")
	var rt map[string]struct {
		Implementation string `json:"implementation"`
		Clone          string `json:"clone"`
		Token0         string `json:"token0"`
		Token1         string `json:"token1"`
		Base           string `json:"base"`
	}
	_ = json.Unmarshal(corpus, &rt)
	x := rt[c.Name]
	dec := func(h string) []byte { b, _ := hex.DecodeString(strings.TrimPrefix(h, "0x")); return b }
	m := &rscMetaModel{cfg: c.Config, pool: c.Pool, code: map[string][]byte{}, anchor: map[string]any{"blockHash": c.Pool.MultiAsset.CurveMeta.BlockHash,
		"requireCanonical": true}}
	m.code[c.Pool.PoolID] = dec(x.Clone)
	m.code[c.Pool.MultiAsset.CurveMeta.Implementation] = dec(x.Implementation)
	m.code[c.Pool.MultiAsset.CurveMeta.BasePool] = dec(x.Base)
	m.code[c.Pool.MultiAsset.Assets[0].Token] = dec(x.Token0)
	m.code[c.Pool.MultiAsset.Assets[1].Token] = dec(x.Token1)

	for i := range m.baseBalances {
		m.baseBalances[i] = new(big.Int).SetUint64(1 + r.Uint64()%1_000_000_000_000_000)
		m.baseAdmins[i] = new(big.Int).SetUint64(1 + r.Uint64()%1_000_000_000)
		for j := 0; j < i; j++ {
			if m.baseBalances[i].Cmp(m.baseBalances[j]) == 0 {
				m.baseBalances[i].Add(m.baseBalances[i], big.NewInt(1))
			}
			if m.baseAdmins[i].Cmp(m.baseAdmins[j]) == 0 {
				m.baseAdmins[i].Add(m.baseAdmins[i], big.NewInt(1))
			}
		}
	}
	m.baseAmp = new(big.Int).SetUint64(1 + r.Uint64()%999999)
	m.baseFee = new(big.Int).SetUint64(r.Uint64() % 5_000_000_001)
	m.baseAdmin = new(big.Int).SetUint64(r.Uint64() % 10_000_000_001)
	m.baseSupply = new(big.Int).SetUint64(1 + r.Uint64()%1_000_000_000_000_000_000)
	m.balances[0] = new(big.Int).SetUint64(1 + r.Uint64())
	m.balances[1] = new(big.Int).SetUint64(1 + r.Uint64())
	m.admins[0] = new(big.Int).SetUint64(r.Uint64() % 1000)
	m.admins[1] = new(big.Int).SetUint64(r.Uint64() % 1000)
	m.amp = big.NewInt(100 + int64(r.Uint64()%99999899))
	m.fee = big.NewInt(4000000 + int64(r.Uint64()%96000001))
	m.vp = new(big.Int).SetUint64(1 + r.Uint64())
	return m
}
func rscMetaAdapter(t *testing.T, m *rscMetaModel) *Adapter {
	return rscMetaAdapterChain(t, m, "evm:31337")
}
func rscMetaAdapterChain(t *testing.T, m *rscMetaModel, chainKey string) *Adapter {
	m.seen = map[string]bool{}
	c := rpc.New([]string{"memory://rsc-meta"}, time.Second, 1<<22)
	c.HTTP.Transport = rscMetaRoundTripper{t: t, m: m}
	return &Adapter{Client: c, Chain: config.Chain{Key: chainKey}}
}

func rscAssertMetaRequested(t *testing.T, m *rscMetaModel) {
	t.Helper()
	addresses := []string{m.pool.PoolID, m.pool.MultiAsset.CurveMeta.Implementation, m.pool.MultiAsset.Assets[0].Token, m.pool.MultiAsset.Assets[1].Token}
	if m.cfg.MultiAsset.EnableUnderlying {
		addresses = append(addresses, domain.CurveMetaBasePool, domain.CurveMetaBaseLP)
	}
	for _, address := range addresses {
		if !m.seen["code:"+address] {
			t.Fatalf("declared meta code was not requested: %s", address)
		}
	}
	if !m.seen["code:"+m.pool.PoolID] || !m.seen["code:"+m.pool.MultiAsset.CurveMeta.Implementation] {
		t.Fatalf("declared meta clone or implementation code was not requested")
	}
	if !m.seen["storage:"+domain.CurveMetaBasePool+":0x5"] && m.cfg.MultiAsset.EnableUnderlying {
		t.Fatalf("declared meta base storage was not requested")
	}
	call := func(to, data string) bool { return m.seen["call:"+to+":"+data] }
	for i := 0; i < 2; i++ {
		arg := fmt.Sprintf("%064x", i)
		for _, data := range []string{selectorCoins + arg, selectorBalances + arg, "0xe2e7d264" + arg} {
			if !call(m.pool.PoolID, data) {
				t.Fatalf("declared meta call was not requested: %s", data)
			}
		}
	}
	for _, data := range []string{"0x76a2f0f0", "0xddca3f43", "0xfee3f7f9"} {
		if !call(m.pool.PoolID, data) {
			t.Fatalf("declared meta parameter call was not requested: %s", data)
		}
	}
	if !call(domain.CurveMetaBasePool, "0xbb7b8b80") {
		t.Fatalf("declared meta virtual price call was not requested")
	}
	if m.cfg.MultiAsset.EnableUnderlying {
		for i := 0; i < 3; i++ {
			arg := fmt.Sprintf("%064x", i)
			for _, data := range []string{selectorCoins + arg, selectorBalances + arg, "0xe2e7d264" + arg} {
				if !call(domain.CurveMetaBasePool, data) {
					t.Fatalf("declared base meta call was not requested: %s", data)
				}
			}
		}
		for _, data := range []string{"0xbb7b8b80", "0xf446c1d0", selectorFee, selectorAdminFee} {
			if !call(domain.CurveMetaBasePool, data) {
				t.Fatalf("declared base parameter call was not requested: %s", data)
			}
		}
		if !call(domain.CurveMetaBaseLP, "0x18160ddd") {
			t.Fatalf("declared base supply call was not requested")
		}
	}
}
func TestRandomStateCurveMeta(t *testing.T) {
	t.Parallel()
	rr := rand.New(rand.NewSource(0x9eedc0de))
	for i := 0; i < 320; i++ {
		m := rscMetaFixture(t, rr)
		got, e := rscMetaAdapter(t, m).readCurveMeta(context.Background(), m.cfg, m.anchor, domain.BlockRef{Number: 100,
			Hash: m.anchor["blockHash"].(string), TimestampMS: 1767225600000})
		if e != nil {
			t.Fatalf("meta valid %d: %v", i, e)
		}
		rscAssertMetaRequested(t, m)
		h := m.cfg.MultiAsset.ExpectedCodeSHA256
		th0 := m.cfg.MultiAsset.Tokens[0].ExpectedCodeSHA256
		th1 := m.cfg.MultiAsset.Tokens[1].ExpectedCodeSHA256
		assets := []domain.MultiAsset{{Token: m.pool.MultiAsset.Assets[0].Token, Balance: domain.Amount(m.balances[0].String()),
			Scaling: m.pool.MultiAsset.Assets[0].Scaling, CodeSHA256: th0}, {Token: m.pool.MultiAsset.Assets[1].Token,
			Balance: domain.Amount(m.balances[1].String()), Scaling: m.pool.MultiAsset.Assets[1].Scaling, CodeSHA256: th1}}
		cm := m.pool.MultiAsset.CurveMeta
		meta := &domain.CurveMetaState{Implementation: cm.Implementation, ImplementationCodeSHA256: cm.ImplementationCodeSHA256, BasePool: cm.BasePool,
			BasePoolCodeSHA256: cm.BasePoolCodeSHA256, BaseVirtualPrice: domain.Amount(m.vp.String()),
			StoredBalances: []domain.Amount{domain.Amount(new(big.Int).Add(m.balances[0], m.admins[0]).String()), domain.Amount(new(big.Int).Add(m.balances[1],
				m.admins[1]).String())}, AdminBalances: []domain.Amount{domain.Amount(m.admins[0].String()), domain.Amount(m.admins[1].String())},
			Timestamp: 1767225600, BlockNumber: 100, BlockHash: m.anchor["blockHash"].(string)}
		expected := domain.Pool{ChainKey: "evm:31337", PoolID: m.pool.PoolID, Protocol: m.pool.Protocol, Token0: m.pool.Token0, Token1: m.pool.Token1,
			Reserve0: assets[0].Balance, Reserve1: assets[1].Balance, FeeNumerator: m.fee.Uint64(), FeeDenominator: 10000000000,
			AdapterVersion: "curve-metausd-direct/5272fd2b-fixed-base-1", TokenBehavior: "standard", MultiAsset: &domain.MultiAssetState{CurveMeta: meta,
				CodeSHA256: h, Assets: assets, Weights: []domain.Amount{}, Amplification: domain.Amount(m.amp.String()), AdminFee: 5000000000}}
		if !reflect.DeepEqual(got, expected) {
			t.Logf("got multi=%+v", got.MultiAsset)
			t.Logf("want multi=%+v", expected.MultiAsset)
			t.Fatalf("meta full mismatch %d", i)
		}
	}
}

func TestRandomStateCurveMetaUnderlying(t *testing.T) {
	t.Parallel()
	r := rand.New(rand.NewSource(0x9eedc0df))
	source, err := rscMetaUnderlyingCodes()
	if err != nil {
		t.Fatal(err)
	}
	baseBalanceValues := map[string]struct{}{}
	baseAdminValues := map[string]struct{}{}
	baseAmpValues := map[string]struct{}{}
	baseFeeValues := map[uint64]struct{}{}
	baseSupplyValues := map[string]struct{}{}
	virtualPrices := map[string]struct{}{}
	for i := 0; i < 320; i++ {
		m := rscMetaFixture(t, r)
		for address, code := range source {
			m.code[address] = append([]byte(nil), code...)
		}
		m.cfg.MultiAsset.EnableUnderlying = true
		m.cfg.MultiAsset.ExpectedBasePoolCodeSHA256 = domain.CurveMetaBaseRuntimeSHA256
		m.cfg.MultiAsset.Tokens[1].ExpectedCodeSHA256 = domain.CurveMetaBaseLPRuntimeSHA256
		m.code[domain.CurveMetaBaseLP] = m.code[domain.CurveMetaBaseLP]
		m.code[m.pool.MultiAsset.Assets[1].Token] = m.code[domain.CurveMetaBaseLP]
		m.cfg.MultiAsset.Tokens[1].Token = domain.CurveMetaBaseLP
		m.pool.MultiAsset.Assets[1].Token = domain.CurveMetaBaseLP
		m.pool.Token1 = domain.CurveMetaBaseLP
		m.cfg.Token1 = domain.CurveMetaBaseLP
		m.anchor["blockHash"] = "0x" + strings.Repeat("f", 64)
		block := domain.BlockRef{Number: uint64(100 + i), Hash: m.anchor["blockHash"].(string), TimestampMS: 1767225600000}
		got, err := rscMetaAdapterChain(t, m, "evm:1").readCurveMeta(context.Background(), m.cfg, m.anchor, block)
		if err != nil {
			t.Fatalf("meta underlying sample %d: %v", i, err)
		}
		rscAssertMetaRequested(t, m)
		th0 := m.cfg.MultiAsset.Tokens[0].ExpectedCodeSHA256
		th1 := m.cfg.MultiAsset.Tokens[1].ExpectedCodeSHA256
		h := m.cfg.MultiAsset.ExpectedCodeSHA256
		assets := []domain.MultiAsset{
			{Token: m.cfg.Token0, Balance: domain.Amount(m.balances[0].String()), Scaling: m.pool.MultiAsset.Assets[0].Scaling, CodeSHA256: th0},
			{Token: domain.CurveMetaBaseLP, Balance: domain.Amount(m.balances[1].String()), Scaling: "1000000000000000000", CodeSHA256: th1},
		}
		cm := m.pool.MultiAsset.CurveMeta
		base := &domain.CurveMetaBasePoolState{
			Balances: []domain.Amount{
				domain.Amount(m.baseBalances[0].String()), domain.Amount(m.baseBalances[1].String()), domain.Amount(m.baseBalances[2].String()),
			},
			AdminBalances: []domain.Amount{
				domain.Amount(m.baseAdmins[0].String()), domain.Amount(m.baseAdmins[1].String()), domain.Amount(m.baseAdmins[2].String()),
			},
			Rates:         []domain.Amount{"1000000000000000000", "1000000000000000000000000000000", "1000000000000000000000000000000"},
			Amplification: domain.Amount(new(big.Int).Mul(m.baseAmp, big.NewInt(100)).String()),
			Fee:           m.baseFee.Uint64(), AdminFee: m.baseAdmin.Uint64(), TotalSupply: domain.Amount(m.baseSupply.String()),
		}
		meta := &domain.CurveMetaState{
			Implementation: cm.Implementation, ImplementationCodeSHA256: cm.ImplementationCodeSHA256,
			BasePool: domain.CurveMetaBasePool, BasePoolCodeSHA256: domain.CurveMetaBaseRuntimeSHA256,
			BaseVirtualPrice: domain.Amount(m.vp.String()),
			StoredBalances: []domain.Amount{
				domain.Amount(new(big.Int).Add(m.balances[0], m.admins[0]).String()),
				domain.Amount(new(big.Int).Add(m.balances[1], m.admins[1]).String()),
			},
			AdminBalances: []domain.Amount{domain.Amount(m.admins[0].String()), domain.Amount(m.admins[1].String())},
			Timestamp:     block.TimestampMS / 1000, BlockNumber: block.Number, BlockHash: block.Hash, BasePoolState: base,
		}
		want := domain.Pool{
			ChainKey: "evm:1", PoolID: m.pool.PoolID, Protocol: m.pool.Protocol,
			Token0: m.pool.Token0, Token1: domain.CurveMetaBaseLP, Reserve0: assets[0].Balance, Reserve1: assets[1].Balance,
			FeeNumerator: m.fee.Uint64(), FeeDenominator: 10000000000,
			AdapterVersion: "curve-metausd-direct/5272fd2b-fixed-base-1", TokenBehavior: "standard",
			MultiAsset: &domain.MultiAssetState{CurveMeta: meta, CodeSHA256: h, Assets: assets, Weights: []domain.Amount{},
				Amplification: domain.Amount(m.amp.String()), AdminFee: 5000000000},
		}
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("meta underlying sample %d full Pool mismatch\ngot=%#v\nwant=%#v", i, got, want)
		}
		baseBalanceValues[m.baseBalances[0].String()] = struct{}{}
		baseAdminValues[m.baseAdmins[0].String()] = struct{}{}
		baseAmpValues[m.baseAmp.String()] = struct{}{}
		baseFeeValues[m.baseFee.Uint64()] = struct{}{}
		baseSupplyValues[m.baseSupply.String()] = struct{}{}
		virtualPrices[m.vp.String()] = struct{}{}
	}
	for name, count := range map[string]int{"base_balance": len(baseBalanceValues), "base_admin": len(baseAdminValues), "base_amp": len(baseAmpValues),
		"base_fee": len(baseFeeValues), "base_supply": len(baseSupplyValues), "virtual_price": len(virtualPrices)} {
		if count < 50 {
			t.Fatalf("meta underlying %s diversity=%d", name, count)
		}
	}
}
func TestRandomStateCurveMetaInvalid(t *testing.T) {
	t.Parallel()
	for i := 0; i < 6; i++ {
		m := rscMetaFixture(t, rand.New(rand.NewSource(int64(10000+i))))
		m.bad = i%5 + 1
		want := []string{"CURVE_META_RATE_ABI", "CURVE_META_COIN_ORDER", "CURVE_META_FEE_OR_AMP", "STABLE_CODE_HASH_MISMATCH", "CURVE_META_FEE_OR_AMP"}[i%5]
		if _, e := rscMetaAdapter(t, m).readCurveMeta(context.Background(), m.cfg, m.anchor, domain.BlockRef{Number: 100,
			Hash: m.anchor["blockHash"].(string), TimestampMS: 1767225600000}); e == nil || !strings.Contains(e.Error(), want) {
			t.Fatalf("meta invalid admitted %d", i)
		}
	}
}

func TestRandomStateCurveMetaBoundaryCoverage(t *testing.T) {
	t.Parallel()
	coverage := [4]int{}
	rr := rand.New(rand.NewSource(0x9fff000))
	for i := 0; i < 20; i++ {
		m := rscMetaFixture(t, rr)
		switch i % 4 {
		case 0:
			m.amp = big.NewInt(100)
		case 1:
			m.amp = big.NewInt(99999999)
		case 2:
			m.fee = big.NewInt(4000000)
		case 3:
			m.fee = big.NewInt(100000000)
		}
		coverage[i%4]++
		if _, e := rscMetaAdapter(t, m).readCurveMeta(context.Background(), m.cfg, m.anchor, domain.BlockRef{Number: 100,
			Hash: m.anchor["blockHash"].(string), TimestampMS: 1767225600000}); e != nil {
			t.Fatalf("meta boundary %d: %v", i, e)
		}
	}
	for k, n := range coverage {
		if n < 5 {
			t.Fatalf("meta boundary %d count=%d", k, n)
		}
	}
}
