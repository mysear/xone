package evm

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
	"strings"
	"testing"
	"time"

	"golang.org/x/crypto/sha3"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

type rsbTridentState struct {
	request      TridentConstantProductRead
	block        domain.BlockRef
	code         string
	digest       string
	codes        map[string]string
	digests      map[string]string
	bytecodeHash string
	reserves     [2]*big.Int
	cumulative   [2]*big.Int
	shares       [2]*big.Int
	elastic      [2]*big.Int
	base         [2]*big.Int
	liquid       [2]*big.Int
	timestamp    uint32
	registered   bool
	bad          string
	args         string
}

func rsbTridentSelector(signature string) string {
	h := sha3.NewLegacyKeccak256()
	_, _ = h.Write([]byte(signature))
	return "0x" + hex.EncodeToString(h.Sum(nil)[:4])
}

func rsbTridentWord(n *big.Int) string {
	b := make([]byte, 32)
	if n != nil {
		n.FillBytes(b)
	}
	return hex.EncodeToString(b)
}

func rsbTridentAddressWord(address string) string {
	return strings.Repeat("0", 24) + strings.TrimPrefix(address, "0x")
}

func rsbTridentKeccak(data []byte) []byte {
	h := sha3.NewLegacyKeccak256()
	_, _ = h.Write(data)
	return h.Sum(nil)
}

func rsbTridentCreate2(factory string, salt, initHash []byte) string {
	f, _ := hex.DecodeString(strings.TrimPrefix(factory, "0x"))
	b := make([]byte, 0, 85)
	b = append(b, 0xff)
	b = append(b, f...)
	b = append(b, salt...)
	b = append(b, initHash...)
	d := rsbTridentKeccak(b)
	return "0x" + hex.EncodeToString(d[12:])
}

func rsbTridentEncodeAddress(address string) string { return rsbTridentAddressWord(address) }

type rsbTridentTransport struct{ state *rsbTridentState }

func (r *rsbTridentTransport) RoundTrip(req *http.Request) (*http.Response, error) {
	b, err := io.ReadAll(req.Body)
	if err != nil {
		return nil, err
	}
	var q struct {
		ID     int               `json:"id"`
		Method string            `json:"method"`
		Params []json.RawMessage `json:"params"`
	}
	if err := json.Unmarshal(b, &q); err != nil {
		return nil, err
	}
	anchor := map[string]any{}
	if q.Method == "eth_getCode" && len(q.Params) == 2 {
		_ = json.Unmarshal(q.Params[1], &anchor)
	} else if q.Method == "eth_call" && len(q.Params) == 2 {
		_ = json.Unmarshal(q.Params[1], &anchor)
	} else {
		return rsbRPCResponse(q.ID, nil, "unexpected request"), nil
	}
	if anchor["blockHash"] != r.state.block.Hash || anchor["requireCanonical"] != true || r.state.bad == "latest" {
		return rsbRPCResponse(q.ID, nil, "wrong anchor"), nil
	}
	if q.Method == "eth_getCode" {
		var address string
		_ = json.Unmarshal(q.Params[0], &address)
		if r.state.bad == "code" {
			return rsbRPCResponse(q.ID, "0x6000", ""), nil
		}
		if code, ok := r.state.codes[strings.ToLower(address)]; ok {
			return rsbRPCResponse(q.ID, code, ""), nil
		}
		return rsbRPCResponse(q.ID, r.state.codes["pool"], ""), nil
	}
	var call map[string]string
	_ = json.Unmarshal(q.Params[0], &call)
	data := call["data"]
	to := strings.ToLower(call["to"])
	word := func(n *big.Int) string { return "0x" + rsbTridentWord(n) }
	addr := r.state.request
	selector := func(sig string) string { return rsbTridentSelector(sig) }
	result := ""
	switch {
	case to == strings.ToLower(addr.Factory) && data == selector("bytecodeHash()"):
		result = "0x" + r.state.bytecodeHash
	case to == strings.ToLower(addr.Factory) && strings.HasPrefix(data, selector("calculatePoolAddress(address,address,uint256,bool)")):
		result = word(new(big.Int).SetBytes(mustHex(strings.TrimPrefix(addr.Pool, "0x"))))
	case to == strings.ToLower(addr.Factory) && data == selector("masterDeployer()"):
		result = word(new(big.Int).SetBytes(mustHex(strings.TrimPrefix(addr.MasterDeployer, "0x"))))
	case to == strings.ToLower(addr.MasterDeployer) && data == selector("bento()"):
		result = word(new(big.Int).SetBytes(mustHex(strings.TrimPrefix(addr.BentoBox, "0x"))))
	case to == strings.ToLower(addr.MasterDeployer) && strings.HasPrefix(data, selector("pools(address)")):
		if r.state.registered {
			result = word(big.NewInt(1))
		} else {
			result = word(big.NewInt(0))
		}
	case to == strings.ToLower(addr.Pool) && data == selector("token0()"):
		if r.state.bad == "binding" {
			result = word(new(big.Int).SetBytes(mustHex(strings.TrimPrefix(addr.Tokens[1], "0x"))))
			break
		}
		result = word(new(big.Int).SetBytes(mustHex(strings.TrimPrefix(addr.Tokens[0], "0x"))))
	case to == strings.ToLower(addr.Pool) && data == selector("token1()"):
		result = word(new(big.Int).SetBytes(mustHex(strings.TrimPrefix(addr.Tokens[1], "0x"))))
	case to == strings.ToLower(addr.Pool) && data == selector("bento()"):
		result = word(new(big.Int).SetBytes(mustHex(strings.TrimPrefix(addr.BentoBox, "0x"))))
	case to == strings.ToLower(addr.Pool) && data == selector("masterDeployer()"):
		result = word(new(big.Int).SetBytes(mustHex(strings.TrimPrefix(addr.MasterDeployer, "0x"))))
	case to == strings.ToLower(addr.Pool) && data == selector("poolIdentifier()"):
		result = "0x" + hex.EncodeToString(append([]byte("Trident:ConstantProduct"), make([]byte, 32-len("Trident:ConstantProduct"))...))
	case to == strings.ToLower(addr.Pool) && data == selector("swapFee()"):
		result = word(new(big.Int).SetUint64(uint64(addr.Fee)))
	case to == strings.ToLower(addr.Pool) && data == selector("getReserves()"):
		if r.state.bad == "reserve-swap" {
			result = "0x" + rsbTridentWord(r.state.reserves[1]) + rsbTridentWord(r.state.reserves[0]) + rsbTridentWord(new(big.Int).SetUint64(uint64(r.state.timestamp)))
		} else {
			result = "0x" + rsbTridentWord(r.state.reserves[0]) + rsbTridentWord(r.state.reserves[1]) + rsbTridentWord(new(big.Int).SetUint64(uint64(r.state.timestamp)))
		}
	case to == strings.ToLower(addr.Pool) && data == selector("price0CumulativeLast()"):
		result = word(r.state.cumulative[0])
	case to == strings.ToLower(addr.Pool) && data == selector("price1CumulativeLast()"):
		result = word(r.state.cumulative[1])
	case to == strings.ToLower(addr.BentoBox) && strings.HasPrefix(data, selector("balanceOf(address,address)")):
		i := 0
		if strings.Contains(data, rsbTridentAddressWord(addr.Tokens[1])) {
			i = 1
		}
		result = word(r.state.shares[i])
	case to == strings.ToLower(addr.BentoBox) && strings.HasPrefix(data, selector("totals(address)")):
		i := 0
		if strings.Contains(data, rsbTridentAddressWord(addr.Tokens[1])) {
			i = 1
		}
		if r.state.bad == "elastic-base" {
			result = "0x" + rsbTridentWord(r.state.base[i]) + rsbTridentWord(r.state.elastic[i])
		} else {
			result = "0x" + rsbTridentWord(r.state.elastic[i]) + rsbTridentWord(r.state.base[i])
		}
	case to == strings.ToLower(addr.Tokens[0]) && strings.HasPrefix(data, selector("balanceOf(address)")):
		result = word(r.state.liquid[0])
	case to == strings.ToLower(addr.Tokens[1]) && strings.HasPrefix(data, selector("balanceOf(address)")):
		result = word(r.state.liquid[1])
	default:
		return rsbRPCResponse(q.ID, nil, "unexpected call"), nil
	}
	if r.state.bad == "truncate" {
		result = "0x00"
	}
	if r.state.bad == "extra" {
		result += strings.Repeat("00", 32)
	}
	return rsbRPCResponse(q.ID, result, ""), nil
}

func mustHex(s string) []byte { b, _ := hex.DecodeString(s); return b }

func rsbTridentAdapter(s *rsbTridentState) *Adapter {
	c := rpc.New([]string{"http://rsb.trident"}, 5*time.Second, 2<<20)
	c.HTTP.Transport = &rsbTridentTransport{state: s}
	return &Adapter{Client: c, Chain: config.Chain{Key: s.block.ChainKey}}
}

func rsbTridentFixture(rng *rand.Rand, i int) *rsbTridentState {
	factory := "0x0000000000000000000000000000000000000001"
	master := "0x0000000000000000000000000000000000000002"
	bento := "0x0000000000000000000000000000000000000003"
	t0 := "0x0000000000000000000000000000000000000011"
	t1 := "0x0000000000000000000000000000000000000012"
	addresses := []string{factory, master, bento, t0, t1}
	codes, digests := map[string]string{}, map[string]string{}
	for j, address := range addresses {
		codeBytes := []byte{0x60, byte(i), 0x60, byte(j + 1), 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3}
		d := sha256.Sum256(codeBytes)
		digests[address] = hex.EncodeToString(d[:])
		codes[address] = "0x" + hex.EncodeToString(codeBytes)
	}
	poolCodeBytes := []byte{0x61, byte(i), 0x01, 0x60, 0x01, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3}
	pd := sha256.Sum256(poolCodeBytes)
	digests["pool"] = hex.EncodeToString(pd[:])
	codes["pool"] = "0x" + hex.EncodeToString(poolCodeBytes)
	initHash := rsbTridentKeccak([]byte{byte(i), 0x42, 0x99})
	block := domain.BlockRef{ChainKey: "evm:31337", Number: uint64(100 + i), Hash: "0x" + strings.Repeat(fmt.Sprintf("%02x", (i+7)%255), 32), TimestampMS: uint64(1700000000+i) * 1000}
	fee := uint32(1 + i%1000)
	twap := i%2 == 1
	if i < 10 {
		twap = true
	}
	args := rsbTridentAddressWord(t0) + rsbTridentAddressWord(t1) + fmt.Sprintf("%064x", uint64(fee)) + fmt.Sprintf("%064x", uint64(btoi(twap)))
	salt := rsbTridentKeccak(mustHex(args))
	pool := rsbTridentCreate2(factory, salt, initHash)
	codes[pool] = codes["pool"]
	digests[pool] = digests["pool"]
	max112 := new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 112), big.NewInt(1))
	max128 := new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 128), big.NewInt(1))
	max256 := new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 256), big.NewInt(1))
	reserve0, reserve1 := new(big.Int).Rand(rng, max112), new(big.Int).Rand(rng, max112)
	share0, share1 := new(big.Int).Add(reserve0, new(big.Int).Rand(rng, new(big.Int).Sub(max128, reserve0))), new(big.Int).Add(reserve1, new(big.Int).Rand(rng, new(big.Int).Sub(max128, reserve1)))
	base0, base1 := new(big.Int).Add(share0, new(big.Int).Rand(rng, new(big.Int).Sub(max128, share0))), new(big.Int).Add(share1, new(big.Int).Rand(rng, new(big.Int).Sub(max128, share1)))
	liquid := [2]*big.Int{new(big.Int).Rand(rng, max128), new(big.Int).Rand(rng, max128)}
	c0, c1 := new(big.Int).Rand(rng, max256), new(big.Int).Rand(rng, max256)
	ts := rng.Uint32()
	if i < 5 {
		reserve0.Set(max112)
		reserve1.Set(max112)
		share0.Set(max128)
		share1.Set(max128)
		base0.Set(max128)
		base1.Set(max128)
		liquid[0].Set(max128)
		liquid[1].Set(max128)
		c0.Set(max256)
		c1.Set(max256)
		ts = ^uint32(0)
		fee = 10000
	}
	if share0.Cmp(reserve0) < 0 {
		share0.Set(reserve0)
	}
	if share1.Cmp(reserve1) < 0 {
		share1.Set(reserve1)
	}
	if base0.Cmp(share0) < 0 {
		base0.Set(share0)
	}
	if base1.Cmp(share1) < 0 {
		base1.Set(share1)
	}
	elastic0 := new(big.Int).Add(big.NewInt(1), new(big.Int).Rand(rng, max128))
	elastic1 := new(big.Int).Add(big.NewInt(1), new(big.Int).Rand(rng, max128))
	if i < 5 {
		elastic0.Sub(max128, big.NewInt(1))
		elastic1.Sub(max128, big.NewInt(1))
	}
	// Recompute CREATE2 inputs after boundary overrides so request and salt match.
	args = rsbTridentAddressWord(t0) + rsbTridentAddressWord(t1) + fmt.Sprintf("%064x", uint64(fee)) + fmt.Sprintf("%064x", uint64(btoi(twap)))
	salt = rsbTridentKeccak(mustHex(args))
	pool = rsbTridentCreate2(factory, salt, initHash)
	codes[pool] = codes["pool"]
	digests[pool] = digests["pool"]
	if !twap {
		ts = 0
		c0.SetInt64(0)
		c1.SetInt64(0)
	}
	return &rsbTridentState{request: TridentConstantProductRead{Pool: pool, Factory: factory, MasterDeployer: master, BentoBox: bento, PoolCode: digests["pool"], FactoryCode: digests[factory], MasterDeployerCode: digests[master], BentoBoxCode: digests[bento], Tokens: [2]string{t0, t1}, TokenCode: [2]string{digests[t0], digests[t1]}, Fee: fee, TWAP: twap}, block: block, code: codes[factory], digest: digests["pool"], codes: codes, digests: digests, bytecodeHash: hex.EncodeToString(initHash), args: args, reserves: [2]*big.Int{reserve0, reserve1}, cumulative: [2]*big.Int{c0, c1}, shares: [2]*big.Int{share0, share1}, elastic: [2]*big.Int{elastic0, elastic1}, base: [2]*big.Int{base0, base1}, liquid: liquid, timestamp: ts, registered: true}
}

func btoi(v bool) int {
	if v {
		return 1
	}
	return 0
}

func TestRandomStateTridentConstantProductWholeRead(t *testing.T) {
	rng := rand.New(rand.NewSource(0x7a11ce))
	for i := 0; i < 200; i++ {
		s := rsbTridentFixture(rng, i)
		got, err := rsbTridentAdapter(s).ReadTridentConstantProduct(context.Background(), s.request, s.block)
		if err != nil {
			t.Fatalf("sample %d: %v", i, err)
		}
		want := domain.TridentState{PoolCodeSHA256: s.request.PoolCode, Factory: domain.TridentContractIdentity{Address: s.request.Factory, CodeSHA256: s.request.FactoryCode}, MasterDeployer: domain.TridentContractIdentity{Address: s.request.MasterDeployer, CodeSHA256: s.request.MasterDeployerCode}, BentoBox: domain.TridentContractIdentity{Address: s.request.BentoBox, CodeSHA256: s.request.BentoBoxCode}, Fee: s.request.Fee, TWAP: s.request.TWAP, BlockHash: s.block.Hash, TimestampMS: s.block.TimestampMS, BlockTimestampLast: s.timestamp}
		for j := 0; j < 2; j++ {
			want.Tokens[j] = domain.TridentBentoTokenState{TokenCodeSHA256: s.request.TokenCode[j], ReserveShares: domain.Amount(s.reserves[j].String()), BalanceShares: domain.Amount(s.shares[j].String()), PriceCumulativeLast: domain.Amount(s.cumulative[j].String()), Elastic: domain.Amount(s.elastic[j].String()), Base: domain.Amount(s.base[j].String()), LiquidBalance: domain.Amount(s.liquid[j].String())}
		}
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("sample %d state mismatch got=%+v", i, got)
		}
	}
}

func TestRandomStateTridentConstantProductRejectsMalformed(t *testing.T) {
	for _, bad := range []string{"create2", "unregistered", "binding", "width", "truncate", "extra", "code"} {
		for i := 0; i < 10; i++ {
			s := rsbTridentFixture(rand.New(rand.NewSource(int64(i+1))), i)
			s.bad = bad
			want := ""
			switch bad {
			case "create2":
				s.request.Pool = "0x00000000000000000000000000000000000000ff"
				want = "TRIDENT_FACTORY_CREATE2_MISMATCH"
			case "unregistered":
				s.registered = false
				want = "TRIDENT_POOL_UNREGISTERED"
			case "binding":
				want = "TRIDENT_POOL_BINDING"
			case "width":
				s.reserves[0] = new(big.Int).Lsh(big.NewInt(1), 112)
				want = "V3_ABI_UNSIGNED_WIDTH"
			case "truncate", "extra":
				want = "STABLE_ABI_SIZE"
			case "code":
				want = "STABLE_CODE_HASH_MISMATCH"
			}
			_, err := rsbTridentAdapter(s).ReadTridentConstantProduct(context.Background(), s.request, s.block)
			if err == nil || !strings.Contains(err.Error(), want) {
				t.Fatalf("%s/%d expected %s got %v", bad, i, want, err)
			}
		}
	}
}
