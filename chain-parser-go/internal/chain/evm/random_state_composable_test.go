package evm

// Independent random-state oracle for Composable Stable v6. Every expected
// field is built from logical state below. Covered chain fields are code hashes,
// vault/pool identity, token order/count, BPT index, balances, decimals and
// scaling, getAmplificationParameter amp/isUpdating, swap fee, both protocol
// fee caches, total supply, collector BPT, yield exemption, join/exit invariant,
// rate-provider positions, current/old/refresh rates, duration/expiry, pool and
// token-info block anchors, and recovery mode.

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"math/big"
	"math/rand"
	"net/http"
	"reflect"
	"sort"
	"strings"
	"testing"
	"time"

	"golang.org/x/crypto/sha3"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

type rcpRate struct {
	provider              string
	digest                string
	current, old, refresh *big.Int
	duration, expires     uint32
}
type rcpState struct {
	pool, vault, collector              string
	block                               domain.BlockRef
	cfg                                 config.PoolConfig
	codes                               map[string]string
	values                              map[string]*big.Int
	balances, scales, tokenInfoBalances []*big.Int
	decimals                            []uint64
	tokenInfoBlocks                     []uint64
	providers                           []string
	rates                               map[int]rcpRate
	bad                                 string
	badIndex                            int
	badDelta                            uint64
	t                                   *testing.T
}

func rcpSelector(signature string) string {
	h := sha3.NewLegacyKeccak256()
	_, _ = h.Write([]byte(signature))
	return "0x" + hex.EncodeToString(h.Sum(nil)[:4])
}
func rcpWord(n *big.Int) string {
	b := make([]byte, 32)
	if n != nil {
		n.FillBytes(b)
	}
	return hex.EncodeToString(b)
}
func rcpAddrWord(a string) string { return strings.Repeat("0", 24) + strings.TrimPrefix(a, "0x") }
func rcpAddress(i int) string     { return fmt.Sprintf("0x%040x", uint64(i)) }
func rcpMustHex(s string) []byte  { b, _ := hex.DecodeString(strings.TrimPrefix(s, "0x")); return b }
func rcpDigest(b []byte) string   { h := sha256.Sum256(b); return hex.EncodeToString(h[:]) }
func rcpN(n uint64) *big.Int      { return new(big.Int).SetUint64(n) }
func rcpRandBits(r *rand.Rand, bits int) *big.Int {
	if bits == 0 {
		return new(big.Int)
	}
	b := make([]byte, (bits+7)/8)
	_, _ = r.Read(b)
	v := new(big.Int).SetBytes(b)
	if extra := len(b)*8 - bits; extra > 0 {
		v.Rsh(v, uint(extra))
	}
	return v
}
func rcpRandNonzero(r *rand.Rand, bits int, used map[string]bool) *big.Int {
	for {
		v := rcpRandBits(r, bits)
		if v.Sign() != 0 && !used[v.String()] {
			used[v.String()] = true
			return v
		}
	}
}
func rcpRandRange(r *rand.Rand, min, max uint64, used map[string]bool) *big.Int {
	for {
		v := min + r.Uint64()%(max-min+1)
		if !used[fmt.Sprint(v)] {
			used[fmt.Sprint(v)] = true
			return new(big.Int).SetUint64(v)
		}
	}
}
func rcpResponse(id any, result any, message string) *http.Response {
	body := map[string]any{"jsonrpc": "2.0", "id": id}
	if message != "" {
		body["error"] = map[string]any{"code": -32000, "message": message}
	} else {
		body["result"] = result
	}
	b, _ := json.Marshal(body)
	return &http.Response{StatusCode: http.StatusOK, Header: make(http.Header), Body: io.NopCloser(strings.NewReader(string(b)))}
}
func (s *rcpState) fatalf(format string, args ...any) {
	if s.t != nil {
		s.t.Fatalf(format, args...)
	}
}

type rcpTransport struct{ state *rcpState }

func (r *rcpTransport) RoundTrip(req *http.Request) (*http.Response, error) {
	var q struct {
		ID     any               `json:"id"`
		Method string            `json:"method"`
		Params []json.RawMessage `json:"params"`
	}
	b, err := io.ReadAll(req.Body)
	if err != nil {
		return nil, err
	}
	if json.Unmarshal(b, &q) != nil || len(q.Params) != 2 {
		r.state.fatalf("malformed RPC request")
		return rcpResponse(q.ID, nil, "bad request"), nil
	}
	var anchor map[string]any
	if json.Unmarshal(q.Params[1], &anchor) != nil || anchor["blockHash"] != r.state.block.Hash || anchor["requireCanonical"] != true {
		r.state.fatalf("wrong fixed block anchor")
		return rcpResponse(q.ID, nil, "wrong anchor"), nil
	}
	if q.Method == "eth_getCode" {
		var address string
		_ = json.Unmarshal(q.Params[0], &address)
		address = strings.ToLower(address)
		if r.state.bad == "code-hash" && address == strings.ToLower(r.state.pool) {
			return rcpResponse(q.ID, "0x6001", ""), nil
		}
		if code, ok := r.state.codes[address]; ok {
			return rcpResponse(q.ID, code, ""), nil
		}
		r.state.fatalf("unknown eth_getCode target %s", address)
		return rcpResponse(q.ID, nil, "unknown target"), nil
	}
	if q.Method != "eth_call" {
		r.state.fatalf("unknown RPC method %s", q.Method)
		return rcpResponse(q.ID, nil, "unknown method"), nil
	}
	var call map[string]string
	_ = json.Unmarshal(q.Params[0], &call)
	to, data := strings.ToLower(call["to"]), strings.ToLower(call["data"])
	word := func(v *big.Int) string { return "0x" + rcpWord(v) }
	addr := func(a string) string { return word(new(big.Int).SetBytes(rcpMustHex(a))) }
	pool, vault := strings.ToLower(r.state.pool), strings.ToLower(r.state.vault)
	selector := func(sig string) string { return rcpSelector(sig) }
	if to == pool {
		switch {
		case data == selector("getVault()"):
			return rcpResponse(q.ID, addr(r.state.vault), ""), nil
		case data == selector("getPoolId()"):
			return rcpResponse(q.ID, r.state.cfg.MultiAsset.PoolID, ""), nil
		case data == selector("getPausedState()"):
			return rcpResponse(q.ID, "0x"+rcpWord(big.NewInt(0))+rcpWord(big.NewInt(0))+rcpWord(big.NewInt(0)), ""), nil
		case data == selector("inRecoveryMode()"):
			v := big.NewInt(0)
			if r.state.bad == "recovery" {
				v.SetInt64(1)
			}
			return rcpResponse(q.ID, word(v), ""), nil
		case data == selector("isExemptFromYieldProtocolFee()"):
			return rcpResponse(q.ID, word(r.state.values["exempt"]), ""), nil
		case data == selector("getLastJoinExitData()"):
			amp, invariant := r.state.values["lastAmp"], r.state.values["lastInvariant"]
			if r.state.bad == "amp-width" {
				amp = new(big.Int).Lsh(big.NewInt(1), 23)
			}
			if r.state.bad == "invariant-width" {
				invariant = new(big.Int).Lsh(big.NewInt(1), 233)
			}
			return rcpResponse(q.ID, "0x"+rcpWord(amp)+rcpWord(invariant), ""), nil
		case data == selector("totalSupply()"):
			return rcpResponse(q.ID, word(r.state.values["supply"]), ""), nil
		case strings.HasPrefix(data, selector("getProtocolFeePercentageCache(uint256)")):
			if len(data) != 74 {
				r.state.fatalf("bad protocol fee calldata")
				return rcpResponse(q.ID, nil, "bad calldata"), nil
			}
			id := new(big.Int).SetBytes(rcpMustHex(data[10:])).Uint64()
			if id != 0 && id != 2 {
				r.state.fatalf("invalid protocol fee id %d", id)
				return rcpResponse(q.ID, nil, "bad id"), nil
			}
			name := "swapProto"
			if id == 2 {
				name = "yieldProto"
			}
			return rcpResponse(q.ID, word(r.state.values[name]), ""), nil
		case strings.HasPrefix(data, selector("balanceOf(address)")):
			if len(data) != 74 || "0x"+data[34:] != strings.ToLower(r.state.collector) {
				r.state.fatalf("balanceOf used wrong address")
				return rcpResponse(q.ID, nil, "bad address"), nil
			}
			return rcpResponse(q.ID, word(r.state.values["collectorBPT"]), ""), nil
		case data == selector("getBptIndex()"):
			return rcpResponse(q.ID, word(r.state.values["bptIndex"]), ""), nil
		case data == selector("getRateProviders()"):
			out := "0x" + rcpWord(rcpN(32)) + rcpWord(rcpN(uint64(len(r.state.providers))))
			for _, p := range r.state.providers {
				out += rcpAddrWord(p)
			}
			return rcpResponse(q.ID, out, ""), nil
		case data == selector("getScalingFactors()"):
			out := "0x" + rcpWord(rcpN(32)) + rcpWord(rcpN(uint64(len(r.state.scales))))
			for _, v := range r.state.scales {
				out += rcpWord(v)
			}
			if r.state.bad == "length" {
				out = out[:len(out)-64]
			}
			return rcpResponse(q.ID, out, ""), nil
		case data == selector("getAmplificationParameter()"):
			// Production stores the first word and validates only the third word.
			// The second isUpdating word is intentionally observed for coverage.
			return rcpResponse(q.ID, "0x"+rcpWord(r.state.values["amp"])+rcpWord(r.state.values["isUpdating"])+rcpWord(rcpN(1000)), ""), nil
		case data == selector("getSwapFeePercentage()"):
			return rcpResponse(q.ID, word(r.state.values["swapFee"]), ""), nil
		case data == selector("decimals()"):
			for i, token := range r.state.cfg.MultiAsset.Tokens {
				if strings.EqualFold(token.Token, r.state.pool) {
					return rcpResponse(q.ID, word(rcpN(r.state.decimals[i])), ""), nil
				}
			}
		case strings.HasPrefix(data, selector("getTokenRateCache(address)")):
			if len(data) != 74 {
				r.state.fatalf("bad rate cache calldata")
				return rcpResponse(q.ID, nil, "bad calldata"), nil
			}
			tok := "0x" + data[len(data)-40:]
			for i, t := range r.state.cfg.MultiAsset.Tokens {
				if strings.EqualFold(tok, t.Token) {
					if _, ok := r.state.rates[i]; !ok {
						r.state.fatalf("rate cache requested without provider")
						return rcpResponse(q.ID, nil, "bad provider"), nil
					}
					x := r.state.rates[i]
					if r.state.bad == "rate-width" {
						x.current = new(big.Int).Lsh(big.NewInt(1), 96)
					}
					if r.state.bad == "expires-width" {
						x.expires = 0
						return rcpResponse(q.ID, "0x"+rcpWord(x.current)+rcpWord(x.old)+rcpWord(rcpN(uint64(x.duration)))+rcpWord(new(big.Int).Lsh(big.NewInt(1), 32)), ""), nil
					}
					return rcpResponse(q.ID, "0x"+rcpWord(x.current)+rcpWord(x.old)+rcpWord(rcpN(uint64(x.duration)))+rcpWord(rcpN(uint64(x.expires))), ""), nil
				}
			}
		}
	} else if to == vault {
		switch {
		case strings.HasPrefix(data, selector("getPool(bytes32)")):
			if len(data) != 74 || "0x"+data[10:] != strings.ToLower(r.state.cfg.MultiAsset.PoolID) {
				r.state.fatalf("getPool used wrong pool id")
				return rcpResponse(q.ID, nil, "bad pool id"), nil
			}
			return rcpResponse(q.ID, "0x"+rcpAddrWord(r.state.pool)+rcpWord(big.NewInt(0)), ""), nil
		case data == selector("getPausedState()"):
			return rcpResponse(q.ID, "0x"+rcpWord(big.NewInt(0))+rcpWord(big.NewInt(0))+rcpWord(big.NewInt(0)), ""), nil
		case data == selector("getProtocolFeesCollector()"):
			return rcpResponse(q.ID, addr(r.state.collector), ""), nil
		case strings.HasPrefix(data, selector("getPoolTokens(bytes32)")):
			if len(data) != 74 || "0x"+data[10:] != strings.ToLower(r.state.cfg.MultiAsset.PoolID) {
				r.state.fatalf("getPoolTokens used wrong pool id")
				return rcpResponse(q.ID, nil, "bad pool id"), nil
			}
			n := len(r.state.cfg.MultiAsset.Tokens)
			last := r.state.values["lastBlock"]
			if r.state.bad == "pool-last" {
				last = new(big.Int).Add(new(big.Int).SetUint64(r.state.block.Number), big.NewInt(1))
			}
			out := "0x" + rcpWord(rcpN(96)) + rcpWord(rcpN(uint64(128+32*n))) + rcpWord(last) + rcpWord(rcpN(uint64(n)))
			toks := r.state.cfg.MultiAsset.Tokens
			if r.state.bad == "token-order" {
				toks = append([]config.MultiTokenConfig(nil), toks...)
				toks[0], toks[1] = toks[1], toks[0]
			}
			for _, t := range toks {
				out += rcpAddrWord(t.Token)
			}
			out += rcpWord(rcpN(uint64(n)))
			for _, b := range r.state.balances {
				out += rcpWord(b)
			}
			return rcpResponse(q.ID, out, ""), nil
		case strings.HasPrefix(data, selector("getPoolTokenInfo(bytes32,address)")):
			if len(data) != 138 || "0x"+data[10:74] != strings.ToLower(r.state.cfg.MultiAsset.PoolID) {
				r.state.fatalf("token info used wrong pool id")
				return rcpResponse(q.ID, nil, "bad pool id"), nil
			}
			tok := "0x" + data[len(data)-40:]
			for i, t := range r.state.cfg.MultiAsset.Tokens {
				if strings.EqualFold(tok, t.Token) {
					cash := r.state.tokenInfoBalances[i]
					managed := big.NewInt(0)
					changed := rcpN(r.state.tokenInfoBlocks[i])
					manager := big.NewInt(0)
					if r.state.bad == "balance-info" && i == r.state.badIndex {
						cash = new(big.Int).Add(cash, big.NewInt(1))
					}
					if r.state.bad == "managed" && i == r.state.badIndex {
						managed = new(big.Int).Add(cash, rcpN(1+r.state.badDelta))
					}
					if r.state.bad == "late" && i == r.state.badIndex {
						changed = new(big.Int).Add(r.state.values["lastBlock"], rcpN(r.state.badDelta))
					}
					if r.state.bad == "manager" && i == r.state.badIndex {
						manager.SetBytes(rcpMustHex(rcpAddress(900000 + int(r.state.badDelta))))
					}
					return rcpResponse(q.ID, "0x"+rcpWord(cash)+rcpWord(managed)+rcpWord(changed)+rcpWord(manager), ""), nil
				}
			}
			r.state.fatalf("unknown token info token %s", tok)
			return rcpResponse(q.ID, nil, "unknown token"), nil
		}
	} else {
		for i, t := range r.state.cfg.MultiAsset.Tokens {
			if strings.EqualFold(to, t.Token) && data == selector("decimals()") {
				return rcpResponse(q.ID, word(rcpN(r.state.decimals[i])), ""), nil
			}
		}
		for i, p := range r.state.providers {
			if p != "0x"+strings.Repeat("0", 40) && strings.EqualFold(to, p) && data == selector("getRate()") {
				return rcpResponse(q.ID, word(r.state.rates[i].refresh), ""), nil
			}
		}
		r.state.fatalf("unknown eth_call target=%s selector=%s", to, data)
		return rcpResponse(q.ID, nil, "unknown call"), nil
	}
	r.state.fatalf("unknown eth_call target=%s selector=%s", to, data)
	return rcpResponse(q.ID, nil, "unknown call"), nil
}

func (s *rcpState) read(t *testing.T) (domain.Pool, error) {
	s.t = t
	c := rpc.New([]string{"http://rcp.invalid"}, 5*time.Second, 2<<20)
	c.HTTP.Transport = &rcpTransport{state: s}
	a := &Adapter{Client: c, Chain: config.Chain{Key: s.block.ChainKey}}
	return a.readMultiAsset(context.Background(), s.cfg, map[string]any{"blockHash": s.block.Hash, "requireCanonical": true}, s.block)
}

func rcpFixture(r *rand.Rand, i int) (*rcpState, domain.Pool) {
	n := 3 + r.Intn(4)
	bpt := r.Intn(n)
	pool := rcpAddress(10)
	vault := rcpAddress(250)
	collector := rcpAddress(249)
	block := domain.BlockRef{ChainKey: "evm:31337", Number: uint64(100000 + r.Uint64()%1000000), Hash: "0x" + hex.EncodeToString([]byte{byte(i + 1)}) + strings.Repeat("ab", 31), TimestampMS: uint64(1700000000+r.Uint64()%1000000) * 1000}
	codes := map[string]string{}
	digest := func(a string, tag byte) string {
		code := make([]byte, 12)
		_, _ = r.Read(code)
		code[0] = 0x60
		code[1] = byte(i)
		code[2] = tag
		codes[strings.ToLower(a)] = "0x" + hex.EncodeToString(code)
		return rcpDigest(code)
	}
	poolDigest := digest(pool, 1)
	poolCode := codes[strings.ToLower(pool)]
	vaultDigest := digest(vault, 2)
	tokens := make([]config.MultiTokenConfig, n)
	balances := make([]*big.Int, n)
	scales := make([]*big.Int, n)
	infoBalances := make([]*big.Int, n)
	decimals := make([]uint64, n)
	infoBlocks := make([]uint64, n)
	providers := make([]string, n)
	zero := "0x" + strings.Repeat("0", 40)
	used := map[string]bool{}
	decimalUsed := map[uint64]bool{}
	for j := 0; j < n; j++ {
		token := rcpAddress(j + 1)
		if j >= bpt {
			token = rcpAddress(j + 11)
		}
		if j == bpt {
			token = pool
		}
		d := digest(token, byte(j+3))
		if j == bpt {
			d = poolDigest
			codes[strings.ToLower(token)] = codes[strings.ToLower(pool)]
		}
		tokens[j] = config.MultiTokenConfig{Token: token, ExpectedCodeSHA256: d}
		for {
			balances[j] = rcpRandBits(r, 112)
			if i%5 == 0 && j == 0 {
				balances[j].SetInt64(0)
			}
			if i%20 == 10 && j == 0 {
				balances[j].Sub(new(big.Int).Lsh(big.NewInt(1), 112), big.NewInt(1))
			}
			if !used[balances[j].String()] {
				used[balances[j].String()] = true
				break
			}
		}
		infoBalances[j] = new(big.Int).Set(balances[j])
		if j == bpt {
			decimals[j] = 18
			decimalUsed[18] = true
		} else {
			for {
				decimals[j] = uint64(r.Intn(18))
				if !decimalUsed[decimals[j]] {
					decimalUsed[decimals[j]] = true
					break
				}
			}
		}
		providers[j] = zero
		infoBlocks[j] = r.Uint64() % (block.Number + 1)
	}
	codes[strings.ToLower(pool)] = poolCode
	rateCount := r.Intn(n)
	eligible := make([]int, 0, n-1)
	for j := range tokens {
		if j != bpt {
			eligible = append(eligible, j)
		}
	}
	r.Shuffle(len(eligible), func(a, b int) { eligible[a], eligible[b] = eligible[b], eligible[a] })
	rates := map[int]rcpRate{}
	for k := 0; k < rateCount; k++ {
		j := eligible[k]
		p := rcpAddress(1000 + i*10 + k)
		pd := digest(p, byte(80+k))
		tokens[j].RateProvider = p
		tokens[j].RateProviderCodeSHA256 = pd
		providers[j] = p
		cur := rcpRandNonzero(r, 96, used)
		old := rcpRandNonzero(r, 96, used)
		ref := rcpRandNonzero(r, 96, used)
		if i%30 == 0 && k == 0 {
			cur.Sub(new(big.Int).Lsh(big.NewInt(1), 96), big.NewInt(1))
			old.Sub(new(big.Int).Lsh(big.NewInt(1), 96), big.NewInt(2))
			ref.Sub(new(big.Int).Lsh(big.NewInt(1), 96), big.NewInt(3))
		}
		stamp := block.TimestampMS / 1000
		cat := (i + j) % 3
		var exp uint64
		ci := false
		if cat == 0 {
			exp = stamp - uint64(1+r.Intn(1000))
			ci = true
		} else if cat == 1 {
			exp = stamp
		} else {
			exp = stamp + uint64(1+r.Intn(1000))
		}
		dur := uint32(r.Uint64())
		if cat == 0 && uint64(dur) > uint64(^uint32(0))-stamp {
			dur = uint32(uint64(^uint32(0)) - stamp)
		}
		if k == 0 && i%10 == 0 {
			dur = 0
		}
		if k == 0 && i%11 == 0 {
			exp = 0
			dur = 0
			ci = true
		}
		if k == 0 && i%13 == 0 {
			exp = ^uint64(uint32(0))
			dur = ^uint32(0)
			ci = false
		}
		tokens[j].RateProviderContextIndependent = ci
		rates[j] = rcpRate{provider: p, digest: pd, current: cur, old: old, refresh: ref, duration: dur, expires: uint32(exp)}
		scales[j] = new(big.Int).Exp(big.NewInt(10), big.NewInt(36-int64(decimals[j])), nil)
		scales[j].Mul(scales[j], cur)
		scales[j].Quo(scales[j], big.NewInt(1000000000000000000))
	}
	for j := range tokens {
		if _, ok := rates[j]; !ok {
			scales[j] = new(big.Int).Exp(big.NewInt(10), big.NewInt(36-int64(decimals[j])), nil)
		}
		if j == bpt {
			scales[j] = rcpN(1000000000000000000)
		}
		if balances[j].Sign() == 0 {
			infoBalances[j].SetInt64(0)
		}
	}
	// domain.BalancerComposableV6State.valid constrains both amp fields to [1000, 5000000].
	amp := rcpRandRange(r, 1000, 5000000, used)
	lastAmp := rcpRandRange(r, 1000, 5000000, used)
	for lastAmp.Cmp(amp) == 0 {
		lastAmp = rcpRandRange(r, 1000, 5000000, used)
	}
	if i%20 == 0 {
		amp.SetUint64(1000)
		lastAmp.SetUint64(5000000)
	}
	if i%20 == 10 {
		amp.SetUint64(5000000)
		lastAmp.SetUint64(1000)
	}
	invariant := rcpRandNonzero(r, 233, used)
	if i%20 == 0 {
		invariant.SetInt64(1)
	}
	if i%20 == 10 {
		invariant.Sub(new(big.Int).Lsh(big.NewInt(1), 233), big.NewInt(1))
	}
	supply := rcpRandNonzero(r, 256, used)
	if supply.Cmp(balances[bpt]) <= 0 {
		supply.Add(supply, balances[bpt])
		supply.Add(supply, big.NewInt(1))
	}
	available := new(big.Int).Sub(supply, balances[bpt])
	collectorBPT := new(big.Int).Mod(rcpRandNonzero(r, 256, used), available)
	swapProto := new(big.Int).Mod(rcpRandNonzero(r, 256, used), big.NewInt(1000000000000000001))
	yieldProto := new(big.Int).Mod(rcpRandNonzero(r, 256, used), big.NewInt(1000000000000000001))
	for yieldProto.Cmp(swapProto) == 0 {
		yieldProto = new(big.Int).Mod(rcpRandNonzero(r, 256, used), big.NewInt(1000000000000000001))
	}
	if i%20 == 0 {
		swapProto.SetInt64(0)
		yieldProto.SetInt64(1)
	}
	if i%20 == 10 {
		swapProto.SetUint64(1000000000000000000)
		yieldProto.SetUint64(999999999999999999)
	}
	swapFee := new(big.Int).Add(big.NewInt(1000000000000), rcpRandBits(r, 57))
	if swapFee.Cmp(big.NewInt(100000000000000000)) >= 0 {
		swapFee.Sub(big.NewInt(100000000000000000), big.NewInt(1))
	}
	if i%20 == 0 {
		swapFee.SetUint64(1000000000000)
	}
	if i%20 == 10 {
		swapFee.SetUint64(99999999999999999)
	}
	lastBlock := r.Uint64() % (block.Number + 1)
	for j := range infoBlocks {
		if infoBlocks[j] > lastBlock {
			infoBlocks[j] = r.Uint64() % (lastBlock + 1)
		}
	}
	vals := map[string]*big.Int{"amp": amp, "lastAmp": lastAmp, "lastInvariant": invariant, "supply": supply, "collectorBPT": collectorBPT, "swapProto": swapProto, "yieldProto": yieldProto, "swapFee": swapFee, "bptIndex": rcpN(uint64(bpt)), "exempt": rcpN(uint64(r.Intn(2))), "isUpdating": rcpN(uint64(r.Intn(2))), "lastBlock": rcpN(lastBlock)}
	cfg := config.PoolConfig{ID: pool, Protocol: domain.ComposableV6Protocol, Token0: tokens[0].Token, Token1: tokens[1].Token, MultiAsset: &config.MultiAssetConfig{ExpectedCodeSHA256: poolDigest, ExpectedVault: vault, ExpectedVaultCodeSHA256: vaultDigest, PoolID: pool + "0000" + strings.Repeat("11", 10), TokenPolicy: "standard-with-own-bpt", Tokens: tokens}}
	s := &rcpState{pool: pool, vault: vault, collector: collector, block: block, cfg: cfg, codes: codes, values: vals, balances: balances, scales: scales, tokenInfoBalances: infoBalances, decimals: decimals, tokenInfoBlocks: infoBlocks, providers: providers, rates: rates, badIndex: r.Intn(n), badDelta: 1 + r.Uint64()%1000}
	codes[strings.ToLower(collector)] = codes[strings.ToLower(pool)]
	state := &domain.MultiAssetState{CodeSHA256: poolDigest, Vault: vault, VaultCodeSHA256: vaultDigest, PoolID: cfg.MultiAsset.PoolID, Assets: make([]domain.MultiAsset, n), Weights: []domain.Amount{}, Amplification: domain.Amount(amp.String()), ComposableV6: &domain.BalancerComposableV6State{TotalSupply: domain.Amount(supply.String()), LastJoinExitAmp: domain.Amount(lastAmp.String()), LastJoinExitInvariant: domain.Amount(invariant.String()), ProtocolSwapFee: domain.Amount(swapProto.String()), ProtocolYieldFee: domain.Amount(yieldProto.String()), FeeCollector: collector, CollectorBPT: domain.Amount(collectorBPT.String()), YieldExempt: vals["exempt"].Sign() != 0}}
	for j, t := range tokens {
		state.Assets[j] = domain.MultiAsset{Token: t.Token, Balance: domain.Amount(balances[j].String()), Scaling: domain.Amount(scales[j].String()), CodeSHA256: t.ExpectedCodeSHA256}
	}
	keys := make([]int, 0, len(rates))
	for j := range rates {
		keys = append(keys, j)
	}
	sort.Ints(keys)
	for _, j := range keys {
		x := rates[j]
		c := domain.BalancerComposableV6RateCache{TokenIndex: uint32(j), Provider: x.provider, ProviderCodeSHA256: x.digest, Current: domain.Amount(x.current.String()), Old: domain.Amount(x.old.String()), Duration: x.duration, Expires: x.expires}
		if block.TimestampMS/1000 > uint64(x.expires) {
			c.ObservedRefreshRate = domain.Amount(x.refresh.String())
		}
		state.ComposableV6.RateCaches = append(state.ComposableV6.RateCaches, c)
	}
	if len(rates) > 0 {
		stamp := block.TimestampMS / 1000
		state.ComposableV6.RateSnapshotTimestamp = &stamp
	}
	ver := domain.ComposableV6Adapter
	if len(rates) > 0 {
		ver = domain.ComposableV6CachedRatesAdapter
	}
	want := domain.Pool{MultiAsset: state, ChainKey: block.ChainKey, PoolID: pool, Protocol: cfg.Protocol, Token0: tokens[0].Token, Token1: tokens[1].Token, Reserve0: state.Assets[0].Balance, Reserve1: state.Assets[1].Balance, FeeNumerator: swapFee.Uint64(), FeeDenominator: 1e18, AdapterVersion: ver, TokenBehavior: "standard"}
	return s, want
}

func rcpExactError(t *testing.T, err error, want string) {
	t.Helper()
	if err == nil || err.Error() != want {
		t.Fatalf("want %s got %v", want, err)
	}
}
func TestRandomStateComposable(t *testing.T) {
	rng := rand.New(rand.NewSource(0xC0DEC0DE))
	positions := make([]int, 6)
	updating := [2]int{}
	expiry := [3]int{}
	providerCount := make([]int, 6)
	decimals := make([]int, 19)
	ampBounds, lastAmpBounds, feeBounds, invariantBounds, balanceMax := [2]int{}, [2]int{}, [2]int{}, [2]int{}, 0
	swapFeeBounds, durationBounds, expiresBounds := [2]int{}, [2]int{}, [2]int{}
	rateMax := [3]int{}
	for i := 0; i < 220; i++ {
		s, want := rcpFixture(rng, i)
		got, err := s.read(t)
		if err != nil {
			t.Fatalf("valid %d: %v rates=%v scales=%v decimals=%v values=%v", i, err, s.rates, s.scales, s.decimals, s.values)
		}
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("sample %d mismatch\nwant=%+v\ngot=%+v", i, want, got)
		}
		if err := got.Validate(); err != nil {
			t.Fatal(err)
		}
		for j, a := range want.MultiAsset.Assets {
			if a.Token == s.pool {
				positions[j]++
			}
			decimals[s.decimals[j]]++
		}
		updating[s.values["isUpdating"].Uint64()]++
		providerCount[len(s.rates)]++
		if s.values["amp"].Uint64() == 1000 {
			ampBounds[0]++
		}
		if s.values["amp"].Uint64() == 5000000 {
			ampBounds[1]++
		}
		if s.values["lastAmp"].Uint64() == 1000 {
			lastAmpBounds[0]++
		}
		if s.values["lastAmp"].Uint64() == 5000000 {
			lastAmpBounds[1]++
		}
		if s.values["swapProto"].Sign() == 0 {
			feeBounds[0]++
		}
		if s.values["swapProto"].Cmp(rcpN(1000000000000000000)) == 0 {
			feeBounds[1]++
		}
		if s.values["swapFee"].Cmp(rcpN(1000000000000)) == 0 {
			swapFeeBounds[0]++
		}
		if s.values["swapFee"].Cmp(rcpN(99999999999999999)) == 0 {
			swapFeeBounds[1]++
		}
		if s.values["lastInvariant"].Cmp(big.NewInt(1)) == 0 {
			invariantBounds[0]++
		}
		if s.values["lastInvariant"].BitLen() == 233 {
			invariantBounds[1]++
		}
		if s.balances[0].BitLen() == 112 {
			balanceMax++
		}
		for _, x := range s.rates {
			if x.duration == 0 {
				durationBounds[0]++
			}
			if x.duration == ^uint32(0) {
				durationBounds[1]++
			}
			if x.expires == 0 {
				expiresBounds[0]++
			}
			if x.expires == ^uint32(0) {
				expiresBounds[1]++
			}
			if x.current.BitLen() == 96 {
				rateMax[0]++
			}
			if x.old.BitLen() == 96 {
				rateMax[1]++
			}
			if x.refresh.BitLen() == 96 {
				rateMax[2]++
			}
			stamp := s.block.TimestampMS / 1000
			if uint64(x.expires) < stamp {
				expiry[0]++
			} else if uint64(x.expires) == stamp {
				expiry[1]++
			} else {
				expiry[2]++
			}
		}
	}
	for i, n := range positions {
		if n < 5 {
			t.Fatalf("BPT position %d coverage %d", i, n)
		}
	}
	if updating[0] < 30 || updating[1] < 30 {
		t.Fatalf("isUpdating coverage %v", updating)
	}
	for i, n := range expiry {
		if n < 30 {
			t.Fatalf("expiry category %d coverage %d", i, n)
		}
	}
	for i, n := range providerCount {
		if n < 5 {
			t.Fatalf("provider count %d coverage %d", i, n)
		}
	}
	for i, n := range decimals {
		if n < 5 {
			t.Fatalf("decimals %d coverage %d", i, n)
		}
	}
	if ampBounds[0] < 5 || ampBounds[1] < 5 || lastAmpBounds[0] < 5 || lastAmpBounds[1] < 5 || feeBounds[0] < 5 || feeBounds[1] < 5 || invariantBounds[0] < 5 || invariantBounds[1] < 5 || balanceMax < 5 {
		t.Fatalf("boundary coverage amp=%v lastAmp=%v fee=%v invariant=%v balanceMax=%d", ampBounds, lastAmpBounds, feeBounds, invariantBounds, balanceMax)
	}
	if swapFeeBounds[0] < 5 || swapFeeBounds[1] < 5 || durationBounds[0] < 5 || durationBounds[1] < 5 || expiresBounds[0] < 5 || expiresBounds[1] < 5 || rateMax[0] < 5 || rateMax[1] < 5 || rateMax[2] < 5 {
		t.Fatalf("packed boundary coverage swapFee=%v duration=%v expires=%v rateMax=%v", swapFeeBounds, durationBounds, expiresBounds, rateMax)
	}
}
func TestRandomStateComposableInvalid(t *testing.T) {
	cases := []struct {
		name, want string
		mutate     func(*rcpState)
	}{{"recovery", "COMPOSABLE_V6_RECOVERY_MODE", func(s *rcpState) { s.bad = "recovery" }}, {"length", "MULTI_ASSET_ARRAY_ABI", func(s *rcpState) { s.bad = "length" }}, {"code-hash", "STABLE_CODE_HASH_MISMATCH", func(s *rcpState) { s.bad = "code-hash" }}, {"token-order", "MULTI_ASSET_RPC_STATE", func(s *rcpState) { s.bad = "token-order" }}, {"rate-expired", "COMPOSABLE_V6_RATE_CACHE_EXPIRED", func(s *rcpState) {
		for j := range s.rates {
			s.cfg.MultiAsset.Tokens[j].RateProviderContextIndependent = false
			x := s.rates[j]
			x.expires = 0
			s.rates[j] = x
			break
		}
	}}, {"timestamp-overflow", "COMPOSABLE_V6_RATE_CACHE_TIMESTAMP_OVERFLOW", func(s *rcpState) {
		for j := range s.rates {
			s.cfg.MultiAsset.Tokens[j].RateProviderContextIndependent = true
			x := s.rates[j]
			x.expires = 0
			x.duration = ^uint32(0)
			s.rates[j] = x
			break
		}
	}}, {"provider", "MULTI_ASSET_RPC_STATE", func(s *rcpState) {
		for j := range s.rates {
			s.providers[j] = rcpAddress(999999)
			break
		}
	}}, {"bpt-index", "MULTI_ASSET_RPC_STATE", func(s *rcpState) { s.values["bptIndex"] = rcpN(99) }}, {"scale", "MULTI_ASSET_RPC_STATE", func(s *rcpState) {
		for j := range s.scales {
			if j != int(s.values["bptIndex"].Uint64()) {
				s.scales[j].Add(s.scales[j], big.NewInt(1))
				break
			}
		}
	}}, {"balance-info", "MULTI_ASSET_RPC_STATE", func(s *rcpState) { s.bad = "balance-info" }}, {"managed-info", "MULTI_ASSET_RPC_STATE", func(s *rcpState) { s.bad = "managed" }}, {"late-info", "MULTI_ASSET_RPC_STATE", func(s *rcpState) { s.bad = "late" }}, {"manager-info", "MULTI_ASSET_RPC_STATE", func(s *rcpState) { s.bad = "manager" }}, {"pool-last", "MULTI_ASSET_RPC_STATE", func(s *rcpState) { s.bad = "pool-last" }}, {"amp-width", "V3_ABI_UNSIGNED_WIDTH", func(s *rcpState) { s.bad = "amp-width" }}, {"invariant-width", "V3_ABI_UNSIGNED_WIDTH", func(s *rcpState) { s.bad = "invariant-width" }}, {"rate-width", "V3_ABI_UNSIGNED_WIDTH", func(s *rcpState) { s.bad = "rate-width" }}, {"expires-width", "V3_ABI_UNSIGNED_WIDTH", func(s *rcpState) { s.bad = "expires-width" }}}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			for i := 0; i < 10; i++ {
				s, _ := rcpFixture(rand.New(rand.NewSource(int64(0xBAD000+i))), i+1000)
				if tc.name == "rate-expired" || tc.name == "timestamp-overflow" || tc.name == "provider" || tc.name == "rate-width" || tc.name == "expires-width" {
					seed := int64(0xBAD000 + i + 10000)
					for len(s.rates) == 0 {
						seed++
						s, _ = rcpFixture(rand.New(rand.NewSource(seed)), i+1000)
					}
				}
				tc.mutate(s)
				_, err := s.read(t)
				rcpExactError(t, err, tc.want)
			}
		})
	}
}
