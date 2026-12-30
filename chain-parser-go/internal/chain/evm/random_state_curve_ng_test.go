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
	rscNGTemplateOnce sync.Once
	rscNGTemplate     []byte
	rscNGTemplateErr  error
)

func rscNGTemplateCode(t *testing.T) []byte {
	rscNGTemplateOnce.Do(func() {
		raw, err := os.ReadFile("../../../test/contracts/curve-ng-runtime-template.json")
		if err != nil {
			rscNGTemplateErr = err
			return
		}
		var f struct {
			Template string `json:"runtime_template_hex"`
		}
		if err := json.Unmarshal(raw, &f); err != nil {
			rscNGTemplateErr = err
			return
		}
		rscNGTemplate, err = hex.DecodeString(f.Template)
		if err != nil {
			rscNGTemplateErr = err
		}
	})
	if rscNGTemplateErr != nil {
		t.Fatal(rscNGTemplateErr)
	}
	return append([]byte(nil), rscNGTemplate...)
}

type rscNGProfileModel struct {
	code, tokenCode  []byte
	pool, blockHash  string
	tokens           []config.MultiTokenConfig
	addresses        []string
	decimals         []uint64
	stored, admin    []*big.Int
	effective, rates []*big.Int
	live             []*big.Int
	last             []*big.Int
	lastD, lastTime  *big.Int
	amp, fee, offpeg *big.Int
	maExp, dma       uint64
	kind             []int
	oracleProvider   []string
	oracleSelector   []string
	oracleObserved   []*big.Int
	oracleTail       []*big.Int
	oracleLong       []bool
	underlying       []string
	underlyingDec    []uint64
	converted        []*big.Int
	shares           []*big.Int
	callAmount       []*big.Int
	storage          map[string]*big.Int
	codes            map[string][]byte
	seen             map[string]bool
}

type rscNGProfileTransport struct {
	t *testing.T
	m *rscNGProfileModel
	a map[string]any
}

func (r rscNGProfileTransport) RoundTrip(req *http.Request) (*http.Response, error) {
	body, err := io.ReadAll(req.Body)
	if err != nil {
		return nil, err
	}
	var q struct {
		ID     json.RawMessage   `json:"id"`
		Method string            `json:"method"`
		Params []json.RawMessage `json:"params"`
	}
	if json.Unmarshal(body, &q) != nil || len(q.Params) < 2 {
		r.t.Fatalf("ng profile malformed request")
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
	var gotAnchor map[string]any
	if json.Unmarshal(q.Params[len(q.Params)-1], &gotAnchor) != nil || !reflect.DeepEqual(gotAnchor, r.a) {
		r.t.Fatalf("ng profile anchor mismatch")
	}
	word := func(v *big.Int) string { return "0x" + rscWord(v) }
	addressWord := func(v string) string { return "0x" + strings.Repeat("0", 24) + v[2:] }
	result := "0x"
	switch q.Method {
	case "eth_getCode":
		var to string
		_ = json.Unmarshal(q.Params[0], &to)
		code, ok := r.m.codes[to]
		if !ok {
			r.t.Fatalf("ng profile undeclared code %s", to)
		}
		result = "0x" + hex.EncodeToString(code)
	case "eth_getStorageAt":
		var slot, target string
		_ = json.Unmarshal(q.Params[0], &target)
		_ = json.Unmarshal(q.Params[1], &slot)
		key := target + ":" + slot
		v, ok := r.m.storage[key]
		if !ok {
			r.t.Fatalf("ng profile undeclared storage %s", key)
		}
		result = word(v)
	case "eth_call":
		var c map[string]string
		_ = json.Unmarshal(q.Params[0], &c)
		data, to := c["data"], c["to"]
		sel := data[:10]
		index := func() int { var n uint64; _, _ = fmt.Sscanf(data[10:], "%x", &n); return int(n) }()
		switch sel {
		case "0x29357750":
			result = word(big.NewInt(int64(len(r.m.addresses))))
		case "0xfd0684b1":
			result = rscNGProfileArray(r.m.rates)
		case "0x14f05979":
			result = rscNGProfileArray(r.m.effective)
		case selectorCoins:
			result = addressWord(r.m.addresses[index])
		case selectorDecimalsWeighted:
			for i, token := range r.m.addresses {
				if token == to {
					result = word(new(big.Int).SetUint64(r.m.decimals[i]))
					break
				}
				if r.m.kind[i] == 3 && r.m.underlying[i] == to {
					result = word(new(big.Int).SetUint64(r.m.underlyingDec[i]))
					break
				}
			}
		case "0xe2e7d264":
			result = word(r.m.admin[index])
		case curveNGSelectorMAExpTime:
			result = word(new(big.Int).SetUint64(r.m.maExp))
		case curveNGSelectorDMaTime:
			result = word(new(big.Int).SetUint64(r.m.dma))
		case selectorAPrecise:
			result = word(r.m.amp)
		case selectorFee:
			result = word(r.m.fee)
		case selectorAdminFee:
			result = word(big.NewInt(5000000000))
		case "0x8edfdd5f":
			result = word(r.m.offpeg)
		case "0x70a08231":
			for i, token := range r.m.addresses {
				if token == to {
					result = word(r.m.live[i])
					break
				}
			}
		case "0x4903b0d1":
			result = word(r.m.stored[index])
		case "0x18160ddd":
			result = word(big.NewInt(1))
		case singletonSelector("asset()"):

			for i, token := range r.m.addresses {
				if token == to && r.m.kind[i] == 3 {
					result = addressWord(r.m.underlying[i])
					break
				}
			}
		case singletonSelector("convertToAssets(uint256)"):

			for i, token := range r.m.addresses {
				if token == to && r.m.kind[i] == 3 {
					result = word(r.m.converted[i])
					break
				}
			}
		default:
			matched := false
			for i, provider := range r.m.oracleProvider {
				if provider != "" && to == provider && sel == r.m.oracleSelector[i] {
					result = word(r.m.oracleObserved[i])
					if r.m.oracleLong[i] {
						result += rscWord(r.m.oracleTail[i])
						if i%3 == 0 {
							result += rscWord(new(big.Int).Add(r.m.oracleTail[i], big.NewInt(1)))
						}
					}
					matched = true
					break
				}
			}
			if !matched {
				r.t.Fatalf("ng profile undeclared selector %s to %s", sel, to)
			}
		}
	default:
		r.t.Fatalf("ng profile unexpected method %s", q.Method)
	}
	out, _ := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": json.RawMessage(q.ID), "result": result})
	return &http.Response{StatusCode: 200, Header: make(http.Header), Body: io.NopCloser(bytes.NewReader(out))}, nil
}

func rscNGProfileArray(values []*big.Int) string {
	out := "0x" + rscWord(big.NewInt(32)) + rscWord(big.NewInt(int64(len(values))))
	for _, v := range values {
		out += rscWord(v)
	}
	return out
}

func rscNGProfileFixture(t *testing.T, r *rand.Rand, kinds []int) *rscNGProfileModel {
	template := rscNGTemplateCode(t)
	n := len(kinds)
	m := &rscNGProfileModel{pool: rscAddress(500), blockHash: "0x" + strings.Repeat("e", 64), kind: kinds, storage: map[string]*big.Int{},
		codes: map[string][]byte{}, addresses: make([]string, n), decimals: make([]uint64, n), stored: make([]*big.Int, n), admin: make([]*big.Int, n),
		effective: make([]*big.Int, n), rates: make([]*big.Int, n), live: make([]*big.Int, n), last: make([]*big.Int, n-1), oracleProvider: make([]string,
			n), oracleSelector: make([]string, n), oracleObserved: make([]*big.Int, n), oracleTail: make([]*big.Int, n), oracleLong: make([]bool, n),
		underlying: make([]string, n), underlyingDec: make([]uint64, n),
		converted: make([]*big.Int, n), shares: make([]*big.Int, n), callAmount: make([]*big.Int, n)}
	imm := make([]byte, curveNGImmutableBytes)
	set := func(off int, v *big.Int) { v.FillBytes(imm[off : off+32]) }
	for _, off := range []int{0, 32, 96, 384, 704, 992, 1280, 1568} {
		set(off, big.NewInt(int64(n)))
	}
	set(672, big.NewInt(0))
	for i := 0; i < n; i++ {
		m.addresses[i] = rscAddress(600 + i)
		m.decimals[i] = uint64(r.Intn(19))
		m.stored[i] = new(big.Int).Lsh(new(big.Int).SetUint64(1+r.Uint64()), uint(65+r.Intn(64)))
		m.admin[i] = new(big.Int).Lsh(new(big.Int).SetUint64(1+r.Uint64()), uint(r.Intn(32)))
		if m.admin[i].Cmp(m.stored[i]) >= 0 {
			m.admin[i] = new(big.Int).SetUint64(1 + uint64(i))
		}
		m.effective[i] = new(big.Int).Sub(m.stored[i], m.admin[i])
		m.rates[i] = new(big.Int).Exp(big.NewInt(10), big.NewInt(int64(36-m.decimals[i])), nil)
		m.live[i] = new(big.Int).Set(m.stored[i])
		if kinds[i] == 2 {
			if i%2 == 0 {
				m.live[i].Add(m.live[i], big.NewInt(1001+int64(i)))
			} else if m.live[i].Cmp(big.NewInt(2000)) > 0 {
				m.live[i].Sub(m.live[i], big.NewInt(1001+int64(i)))
			}
			m.effective[i].Sub(m.live[i], m.admin[i])
		}
		m.shares[i] = big.NewInt(1)
		set(128+i*32, new(big.Int).SetUint64(uint64(600+i)))
		set(736+i*32, m.rates[i])
		set(416+i*32, big.NewInt(int64(kinds[i])))
		if kinds[i] == 1 {
			m.oracleProvider[i] = rscAddress(700 + i)
			m.oracleSelector[i] = rscSelector(fmt.Sprintf("oracle%d()", i))
			m.oracleObserved[i] = new(big.Int).Lsh(new(big.Int).SetUint64(1+r.Uint64()), uint(r.Intn(48)))
			m.oracleObserved[i].Add(m.oracleObserved[i], new(big.Int).SetUint64(1+r.Uint64()%999999999999999999))
			base := new(big.Int).Exp(big.NewInt(10), big.NewInt(int64(36-m.decimals[i])), nil)
			m.rates[i] = new(big.Int).Quo(new(big.Int).Mul(base, m.oracleObserved[i]), big.NewInt(1000000000000000000))
			if m.rates[i].Sign() == 0 {
				m.rates[i].SetUint64(1)
			}
			m.oracleTail[i] = new(big.Int).Lsh(new(big.Int).SetUint64(1+r.Uint64()), uint(r.Intn(64)))
			m.oracleLong[i] = true
			packed := make([]byte, 32)
			b, _ := hex.DecodeString(m.oracleProvider[i][2:])
			copy(packed[12:], b)
			sb, _ := hex.DecodeString(m.oracleSelector[i][2:])
			copy(packed[:4], sb)
			set(1024+i*32, new(big.Int).SetBytes(packed))
			m.codes[m.oracleProvider[i]] = []byte{0x61, byte(i), 0x55}
		} else if kinds[i] == 3 {
			m.underlying[i] = rscAddress(800 + i)
			m.underlyingDec[i] = uint64(r.Intn(int(19 - m.decimals[i])))
			m.converted[i] = new(big.Int).SetUint64(1 + r.Uint64()%999999999999999999)
			m.callAmount[i] = new(big.Int).Exp(big.NewInt(10), big.NewInt(int64(m.decimals[i])), nil)
			set(1312+i*32, m.callAmount[i])
			set(1600+i*32, new(big.Int).Exp(big.NewInt(10), big.NewInt(int64(18-m.underlyingDec[i])), nil))
			base := new(big.Int).Exp(big.NewInt(10), big.NewInt(int64(54-m.decimals[i]-m.underlyingDec[i])), nil)
			m.rates[i] = new(big.Int).Quo(new(big.Int).Mul(base, m.converted[i]), big.NewInt(1000000000000000000))
			if m.rates[i].Sign() == 0 {
				m.rates[i].SetUint64(1)
			}
			m.codes[m.underlying[i]] = []byte{0x62, byte(i), 0x55}
		}
		set(736+i*32, new(big.Int).Exp(big.NewInt(10), big.NewInt(int64(36-m.decimals[i])), nil))
	}
	for i := range m.last {
		high := new(big.Int).SetUint64(1 + r.Uint64()%2_000_000_000_000_000_000)
		m.last[i] = new(big.Int).Lsh(high, 128)
		m.last[i].Or(m.last[i], new(big.Int).SetUint64(1+r.Uint64()%2_000_000_000_000_000_000))
	}
	m.lastD = new(big.Int).Lsh(new(big.Int).SetUint64(1+r.Uint64()), uint(128))
	m.lastD.Or(m.lastD, new(big.Int).SetUint64(1+r.Uint64()))
	timeHigh := uint64(1 + r.Uint64()%98)
	timeLow := uint64(1 + r.Uint64()%98)
	if timeLow == timeHigh {
		timeLow = (timeLow % 98) + 1
	}
	m.lastTime = new(big.Int).Lsh(new(big.Int).SetUint64(timeHigh), 128)
	m.lastTime.Or(m.lastTime, new(big.Int).SetUint64(timeLow))
	m.amp = big.NewInt(100 + int64(r.Intn(99999899)))
	m.fee = big.NewInt(4000000 + int64(r.Intn(96000001)))
	m.maExp = uint64(10 + r.Intn(1000))
	m.dma = uint64(20 + r.Intn(1000))
	capOffpeg, _ := new(big.Int).SetString("50000000000000000000", 10)
	limit := new(big.Int).Quo(capOffpeg, m.fee)
	m.offpeg = new(big.Int).Add(big.NewInt(1), new(big.Int).Mod(new(big.Int).SetUint64(r.Uint64()), limit))
	for i := 0; i < n; i++ {
		m.storage[m.pool+fmt.Sprintf(":0x%x", 2+i)] = m.stored[i]
	}
	for i := 0; i < n-1; i++ {
		m.storage[m.pool+fmt.Sprintf(":0x%x", 26+i)] = m.last[i]
	}
	m.storage[m.pool] = big.NewInt(int64(n))
	m.storage[m.pool+":0x1"] = big.NewInt(int64(n))
	m.storage[m.pool+":0x10"] = big.NewInt(int64(n))
	m.storage[m.pool+":0x19"] = big.NewInt(int64(n - 1))
	m.storage[m.pool+":0x22"] = m.lastD
	m.storage[m.pool+":0x25"] = m.lastTime
	for _, k := range m.kind {
		if k == 2 {
			set(672, big.NewInt(1))
			break
		}
	}
	m.code = append(append([]byte{}, template...), imm...)
	m.codes[m.pool] = m.code
	m.tokenCode = []byte{0x60, 0x02, 0x55}
	for _, a := range m.addresses {
		m.codes[a] = m.tokenCode
	}
	return m
}

func rscNGProfileConfig(m *rscNGProfileModel) config.PoolConfig {
	h := sha256.Sum256(m.code)
	toks := make([]config.MultiTokenConfig, len(m.addresses))
	for i := range toks {
		th := sha256.Sum256(m.codes[m.addresses[i]])
		toks[i] = config.MultiTokenConfig{Token: m.addresses[i], ExpectedCodeSHA256: hex.EncodeToString(th[:])}
		if m.kind[i] == 1 {
			ph := sha256.Sum256(m.codes[m.oracleProvider[i]])
			toks[i].CurveNGOracle = &config.CurveNGOracleConfig{Provider: m.oracleProvider[i], ProviderCodeSHA256: hex.EncodeToString(ph[:]),
				Selector: m.oracleSelector[i]}
		} else if m.kind[i] == 3 {
			uh := sha256.Sum256(m.codes[m.underlying[i]])
			toks[i].CurveNGErc4626 = &config.CurveNGErc4626Config{UnderlyingToken: m.underlying[i], UnderlyingCodeSHA256: hex.EncodeToString(uh[:])}
		} else if m.kind[i] == 2 {
			toks[i].CurveNGRebasing = true
		}
	}
	return config.PoolConfig{ID: m.pool, Protocol: "curve-stableswap-ng", Token0: m.addresses[0], Token1: m.addresses[1], FeeNumerator: m.fee.Uint64(),
		FeeDenominator: 10000000000, MultiAsset: &config.MultiAssetConfig{ExpectedCodeSHA256: hex.EncodeToString(h[:]), TokenPolicy: "standard-no-bpt", Tokens: toks}}
}

func rscAssertNGProfileRequested(t *testing.T, m *rscNGProfileModel) {
	t.Helper()
	if !m.seen["code:"+m.pool] {
		t.Fatalf("declared NG pool code was not requested")
	}
	for _, token := range m.addresses {
		if !m.seen["code:"+token] {
			t.Fatalf("declared NG token code was not requested: %s", token)
		}
	}
	for i := range m.addresses {
		if !m.seen[fmt.Sprintf("storage:%s:0x%x", m.pool, 2+i)] {
			t.Fatalf("declared NG balance slot was not requested: %d", i)
		}
	}
	for _, slot := range []string{"0x1", "0x10", "0x19", "0x22", "0x25"} {
		if !m.seen["storage:"+m.pool+":"+slot] {
			t.Fatalf("declared NG storage reply was not requested: %s", slot)
		}
	}
	for i := range m.last {
		if !m.seen[fmt.Sprintf("storage:%s:0x%x", m.pool, 26+i)] {
			t.Fatalf("declared NG price storage was not requested: %d", i)
		}
	}
	call := func(to, data string) bool { return m.seen["call:"+to+":"+data] }
	for _, data := range []string{"0x29357750", "0xfd0684b1", "0x14f05979", curveNGSelectorMAExpTime, curveNGSelectorDMaTime, selectorAPrecise,
		selectorFee, selectorAdminFee, "0x8edfdd5f"} {
		if !call(m.pool, data) {
			t.Fatalf("declared NG pool call was not requested: %s", data)
		}
	}
	for i, token := range m.addresses {
		arg := fmt.Sprintf("%064x", i)
		for _, data := range []string{selectorCoins + arg, "0xe2e7d264" + arg} {
			if !call(m.pool, data) {
				t.Fatalf("declared NG indexed call was not requested: %s", data)
			}
		}
		if !call(token, selectorDecimalsWeighted) {
			t.Fatalf("declared NG decimals call was not requested: %s", token)
		}
		switch m.kind[i] {
		case 1:
			if !m.seen["code:"+m.oracleProvider[i]] || !call(m.oracleProvider[i], m.oracleSelector[i]+strings.Repeat("0", 56)) {
				t.Fatalf("declared NG oracle reply was not requested: %d", i)
			}
		case 3:
			if !m.seen["code:"+m.underlying[i]] || !call(token, singletonSelector("asset()")) || !call(m.underlying[i],
				selectorDecimalsWeighted) || !call(token, singletonSelector("convertToAssets(uint256)")+fmt.Sprintf("%064x", m.callAmount[i])) {
				t.Fatalf("declared NG ERC-4626 reply was not requested: %d", i)
			}
		case 2:
			data := singletonSelector("balanceOf(address)") + strings.Repeat("0", 24) + m.pool[2:]
			if !call(token, data) {
				t.Fatalf("declared NG rebasing reply was not requested: %d", i)
			}
		}
	}
}

func rscNGProfileExpected(m *rscNGProfileModel, a map[string]any, block domain.BlockRef) domain.Pool {
	h := sha256.Sum256(m.code)
	assets := make([]domain.MultiAsset, len(m.addresses))
	for i := range assets {
		th := sha256.Sum256(m.codes[m.addresses[i]])
		assets[i] = domain.MultiAsset{Token: m.addresses[i], Balance: domain.Amount(m.effective[i].String()), Scaling: domain.Amount(m.rates[i].String()),
			CodeSHA256: hex.EncodeToString(th[:])}
	}
	ng := &domain.CurveNGState{StoredBalances: make([]domain.Amount, len(m.addresses)), AdminBalances: make([]domain.Amount, len(m.addresses)),
		LastPricesPacked: make([]domain.Amount, len(m.last)), LastDPacked: domain.Amount(m.lastD.String()), MALastTime: domain.Amount(m.lastTime.String()),
		MAExpTime: m.maExp, DMaTime: m.dma, Timestamp: block.TimestampMS / 1000, BlockNumber: block.Number, BlockHash: block.Hash,
		OffpegFeeMultiplier: domain.Amount(m.offpeg.String())}
	for i := range m.addresses {
		ng.StoredBalances[i] = domain.Amount(m.stored[i].String())
		ng.AdminBalances[i] = domain.Amount(m.admin[i].String())
	}
	for i := range m.last {
		ng.LastPricesPacked[i] = domain.Amount(m.last[i].String())
	}
	adapter := "curve-stableswap-ng/3332cd44-standard-1"
	for i, k := range m.kind {
		switch k {
		case 1:
			ph := sha256.Sum256(m.codes[m.oracleProvider[i]])
			ng.OracleRates = append(ng.OracleRates, domain.CurveNGOracleRate{TokenIndex: uint32(i), Provider: m.oracleProvider[i],
				ProviderCodeSHA256: hex.EncodeToString(ph[:]), Selector: m.oracleSelector[i], TokenDecimals: uint32(m.decimals[i]),
				ObservedRate: domain.Amount(m.oracleObserved[i].String())})
			adapter = domain.CurveNGOracleAdapter
		case 3:
			uh := sha256.Sum256(m.codes[m.underlying[i]])
			ng.Erc4626Rates = append(ng.Erc4626Rates, domain.CurveNGErc4626Rate{TokenIndex: uint32(i), UnderlyingToken: m.underlying[i],
				UnderlyingCodeSHA256: hex.EncodeToString(uh[:]), ShareDecimals: uint32(m.decimals[i]), UnderlyingDecimals: uint32(m.underlyingDec[i]),
				ConvertedAssets: domain.Amount(m.converted[i].String())})
			if adapter != domain.CurveNGOracleAdapter {
				adapter = domain.CurveNGErc4626Adapter
			}
		case 2:
			ng.RebasingTokenIndices = append(ng.RebasingTokenIndices, uint32(i))
			ng.LiveBalances = make([]domain.Amount, len(m.addresses))
			for j := range m.live {
				ng.LiveBalances[j] = domain.Amount(m.live[j].String())
			}
			adapter = domain.CurveNGRebasingAdapter
		}
	}
	for _, k := range m.kind {
		if k == 2 {
			adapter = domain.CurveNGRebasingAdapter
			break
		}
	}
	return domain.Pool{ChainKey: "evm:31337", PoolID: m.pool, Protocol: "curve-stableswap-ng", Token0: m.addresses[0], Token1: m.addresses[1],
		Reserve0: assets[0].Balance, Reserve1: assets[1].Balance, FeeNumerator: m.fee.Uint64(), FeeDenominator: 10000000000, AdapterVersion: adapter,
		TokenBehavior: "standard", MultiAsset: &domain.MultiAssetState{CodeSHA256: hex.EncodeToString(h[:]), Assets: assets, Weights: []domain.Amount{},
			Amplification: domain.Amount(m.amp.String()), AdminFee: 5000000000, CurveNG: ng}}
}

func TestRandomStateCurveNGProfiles(t *testing.T) {
	t.Parallel()
	a := map[string]any{"blockHash": "0x" + strings.Repeat("e", 64), "requireCanonical": true}
	profiles := []int{0, 1, 3, 2}
	liveDistinct := 0
	positionCounts := [4][3]int{}
	mixedDynamic := 0
	mixedRebasing := 0
	multiSame := [4]int{}
	observedValues := map[string]struct{}{}
	convertedValues := map[string]struct{}{}
	longOracle, oracleCount := 0, 0
	lastDValues := map[string]struct{}{}
	lastTimeValues := map[string]struct{}{}
	offpegValues := map[string]struct{}{}
	storedValues := map[string]struct{}{}
	adminValues := map[string]struct{}{}
	liveValues := map[string]struct{}{}
	highWidth := [3]int{}
	for pi, profileKind := range profiles {
		for i := 0; i < 100; i++ {
			n := 2 + i%7
			kinds := make([]int, n)
			pos := (i + pi*3) % n
			kinds[pos] = profileKind
			if pos == 0 {
				positionCounts[profileKind][0]++
			} else if pos == n-1 {
				positionCounts[profileKind][2]++
			} else {
				positionCounts[profileKind][1]++
			}
			if pi == 1 && i < 40 && n > 2 {
				other := (pos + 1 + i%(n-1)) % n
				if other == pos {
					other = (other + 1) % n
				}
				kinds[other] = 3
				mixedDynamic++
			}
			if pi == 1 && i >= 40 && n > 3 {
				other := (pos + 1) % n
				if other == pos {
					other = (other + 1) % n
				}
				kinds[other] = 1
			}
			if pi == 3 && i < 40 && n > 2 {
				other := (pos + 1) % n
				kinds[other] = 1
				mixedRebasing++
			}
			if pi == 2 && i < 20 && n > 3 {
				kinds[(pos+1)%n] = 3
			}
			if pi == 3 && i >= 40 && n > 3 {
				other := (pos + 1) % n
				if other == pos {
					other = (other + 1) % n
				}
				kinds[other] = 2
			}
			if pi == 2 && i >= 40 && n > 3 {
				other := (pos + 1) % n
				if other == pos {
					other = (other + 1) % n
				}
				kinds[other] = 3
			}
			m := rscNGProfileFixture(t, rand.New(rand.NewSource(int64(0xabcdef+pi*1000+i))), kinds)
			for kind := 1; kind <= 3; kind++ {
				count := 0
				for _, value := range kinds {
					if value == kind {
						count++
					}
				}
				if count >= 2 {
					multiSame[kind]++
				}
			}
			ad := rpc.New([]string{"memory://rsc-ng-profile"}, time.Second, 1<<20)
			ad.HTTP.Transport = rscNGProfileTransport{t: t, m: m, a: a}
			got, err := (&Adapter{Client: ad, Chain: config.Chain{Key: "evm:31337"}}).readCurveNG(context.Background(), rscNGProfileConfig(m), a,
				domain.BlockRef{Number: 100, Hash: a["blockHash"].(string), TimestampMS: 100000})
			if err != nil {
				t.Fatalf("ng profile %d sample %d: %v", pi, i, err)
			}
			rscAssertNGProfileRequested(t, m)
			want := rscNGProfileExpected(m, a, domain.BlockRef{Number: 100, Hash: a["blockHash"].(string), TimestampMS: 100000})
			if !reflect.DeepEqual(got, want) {
				t.Fatalf("ng profile %d sample %d full Pool mismatch", pi, i)
			}
			if pi == 3 {
				for j, kind := range m.kind {
					if kind == 2 && m.live[j].Cmp(m.stored[j]) != 0 {
						liveDistinct++
						break
					}
				}
			}
			for _, v := range m.last {
				lastDValues[v.String()] = struct{}{}
			}
			lastDValues[m.lastD.String()] = struct{}{}
			lastTimeValues[m.lastTime.String()] = struct{}{}
			offpegValues[m.offpeg.String()] = struct{}{}
			for j := range m.addresses {
				storedValues[m.stored[j].String()] = struct{}{}
				adminValues[m.admin[j].String()] = struct{}{}
				liveValues[m.live[j].String()] = struct{}{}
				if m.stored[j].BitLen() > 64 {
					highWidth[0]++
				}
				if m.admin[j].BitLen() > 64 {
					highWidth[1]++
				}
				if m.live[j].BitLen() > 64 {
					highWidth[2]++
				}
			}
			for i, k := range m.kind {
				if k == 1 {
					observedValues[m.oracleObserved[i].String()] = struct{}{}
					oracleCount++
					if m.oracleLong[i] {
						longOracle++
					}
				}
				if k == 3 {
					convertedValues[m.converted[i].String()] = struct{}{}
				}
			}
		}
	}
	if liveDistinct < 100 {
		t.Fatalf("rebasing live balances differed from stored in only %d samples", liveDistinct)
	}
	if mixedDynamic < 30 || mixedRebasing < 20 {
		t.Fatalf("NG mixed dynamic=%d mixed rebasing=%d", mixedDynamic, mixedRebasing)
	}
	if longOracle*2 < oracleCount {
		t.Fatalf("NG long oracle replies=%d of %d", longOracle, oracleCount)
	}
	for kind := 1; kind <= 3; kind++ {
		if multiSame[kind] < 20 {
			t.Fatalf("NG multiple kind %d count=%d", kind, multiSame[kind])
		}
	}
	for kind := 1; kind <= 3; kind++ {
		for position, count := range positionCounts[kind] {
			if count < 10 {
				t.Fatalf("NG kind %d position %d count=%d", kind, position, count)
			}
		}
	}
	if len(observedValues) < 50 || len(convertedValues) < 50 || len(lastDValues) < 50 ||
		len(lastTimeValues) < 50 || len(offpegValues) < 50 || len(storedValues) < 50 ||
		len(adminValues) < 50 || len(liveValues) < 50 {
		t.Fatalf("NG diversity observed=%d converted=%d lastD=%d lastTime=%d offpeg=%d "+
			"stored=%d admin=%d live=%d", len(observedValues), len(convertedValues),
			len(lastDValues), len(lastTimeValues), len(offpegValues), len(storedValues),
			len(adminValues), len(liveValues))
	}
	if highWidth[0] < 50 || highWidth[1] < 50 || highWidth[2] < 50 {
		t.Fatalf("NG high-width stored=%d admin=%d live=%d", highWidth[0], highWidth[1], highWidth[2])
	}
}
