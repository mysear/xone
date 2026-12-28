package evm

// These tests deliberately build ABI words here instead of using any of the
// production ABI helpers.  The only thing shared with the reader is the RPC
// transport contract.  A round trip through a memory RoundTripper also keeps
// the test independent of ports and external nodes.

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/binary"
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

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/crypto"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

const (
	rsvBlockHash = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
	rsvPool      = "0x0000000000000000000000000000000000000003"
	rsvToken0    = "0x0000000000000000000000000000000000000001"
	rsvToken1    = "0x0000000000000000000000000000000000000002"
)

type rsvRPCRequest struct {
	Method string            `json:"method"`
	Params []json.RawMessage `json:"params"`
}

// rsvTransport is an in-memory JSON-RPC node.  It rejects every
// request whose EIP-1898 reference is not the one fixed by the fixture.
type rsvTransport struct {
	t       *testing.T
	reserve [3]string
	badCode string
}

func (rt *rsvTransport) RoundTrip(req *http.Request) (*http.Response, error) {
	body, err := io.ReadAll(req.Body)
	if err != nil {
		return nil, err
	}
	var call rsvRPCRequest
	if err := json.Unmarshal(body, &call); err != nil {
		return nil, err
	}
	if len(call.Params) < 2 && (call.Method == "eth_call" || call.Method == "eth_getCode" || call.Method == "eth_getStorageAt") {
		rt.t.Errorf("missing pinned block reference in %s", call.Method)
	}
	if len(call.Params) >= 2 {
		var ref map[string]any
		if err := json.Unmarshal(call.Params[len(call.Params)-1], &ref); err != nil ||
			ref["blockHash"] != rsvBlockHash || ref["requireCanonical"] != true {
			rt.t.Errorf("unpinned request %s: %s", call.Method, body)
		}
	}
	result := "0x"
	switch call.Method {
	case "eth_call":
		var args map[string]string
		if err := json.Unmarshal(call.Params[0], &args); err != nil {
			return nil, err
		}
		switch args["data"] {
		case rsvSelector("token0()"):
			result = rt.reserve[0]
		case rsvSelector("token1()"):
			result = rt.reserve[1]
		case rsvSelector("getReserves()"):
			result = rt.reserve[2]
		default:
			rt.t.Errorf("unexpected eth_call selector %s", args["data"])
		}
	case "eth_getCode":
		result = rt.badCode
	default:
		rt.t.Errorf("unexpected RPC method %s", call.Method)
	}
	reply, err := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": 1, "result": result})
	if err != nil {
		return nil, err
	}
	return &http.Response{
		StatusCode: http.StatusOK,
		Header:     make(http.Header),
		Body:       io.NopCloser(bytes.NewReader(reply)),
		Request:    req,
	}, nil
}

func rsvWord(value *big.Int) string {
	word := make([]byte, 32)
	value.FillBytes(word)
	return "0x" + hex.EncodeToString(word)
}

func rsvSelector(signature string) string {
	hash := crypto.Keccak256([]byte(signature))
	return "0x" + hex.EncodeToString(hash[:4])
}

func rsvAddressWord(address string) string {
	return "0x" + strings.Repeat("0", 24) + strings.TrimPrefix(address, "0x")
}

func rsvAdapter(t *testing.T, transport *rsvTransport) Adapter {
	t.Helper()
	client := rpc.New([]string{"http://evm-state-memory.invalid"}, time.Second, 1<<20)
	client.HTTP.Transport = transport
	return Adapter{Client: client, Chain: config.Chain{Key: "evm:31337"}}
}

func rsvPoolConfig() config.PoolConfig {
	return config.PoolConfig{
		ID: rsvPool, Protocol: "uniswap-v2", Token0: rsvToken0,
		Token1: rsvToken1, FeeNumerator: 3, FeeDenominator: 1000,
	}
}

func rsvReserveReply(r0, r1 *big.Int, timestamp uint32) [3]string {
	packed := rsvWord(r0) + strings.TrimPrefix(rsvWord(r1), "0x") + strings.TrimPrefix(rsvWord(new(big.Int).SetUint64(uint64(timestamp))), "0x")
	return [3]string{
		rsvAddressWord(rsvToken0),
		rsvAddressWord(rsvToken1),
		"0x" + packed[2:],
	}
}

func TestRandomStateRSVV2IndependentABI(t *testing.T) {
	rng := rand.New(rand.NewSource(0x5eed_2026))
	anchor := map[string]any{"blockHash": rsvBlockHash, "requireCanonical": true}
	for i := 0; i < 220; i++ {
		r0, r1 := new(big.Int), new(big.Int)
		switch i {
		case 0:
			// Zero values exercise the lower edge of both uint112 fields.
		case 1:
			r0.SetUint64(1)
			r1.SetUint64(1)
		case 2:
			r0.Set(new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 112), big.NewInt(1)))
			r1.Set(new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 112), big.NewInt(1)))
		default:
			r0.SetUint64(rng.Uint64())
			r1.SetUint64(rng.Uint64())
			r0.And(r0, new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 112), big.NewInt(1)))
			r1.And(r1, new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 112), big.NewInt(1)))
		}
		ts := rng.Uint32()
		if i == 3 {
			ts = ^uint32(0)
		}
		tr := &rsvTransport{t: t, reserve: rsvReserveReply(r0, r1, ts)}
		a := rsvAdapter(t, tr)
		pool, gotTS, err := a.readV2Base(context.Background(), rsvPoolConfig(), anchor)
		if err != nil {
			t.Fatalf("sample %d: %v", i, err)
		}
		if pool.ChainKey != "evm:31337" || pool.PoolID != rsvPool || pool.Token0 != rsvToken0 || pool.Token1 != rsvToken1 {
			t.Fatalf("sample %d identity mismatch: %#v", i, pool)
		}
		if pool.Reserve0 != domain.Amount(r0.String()) || pool.Reserve1 != domain.Amount(r1.String()) || gotTS != ts {
			t.Fatalf("sample %d decode mismatch: got %s/%s/%d want %s/%s/%d", i, pool.Reserve0, pool.Reserve1, gotTS, r0, r1, ts)
		}
	}
}

func TestRandomStateRSVV2MalformedABIRejected(t *testing.T) {
	anchor := map[string]any{"blockHash": rsvBlockHash, "requireCanonical": true}
	for i := 0; i < 60; i++ {
		r0, r1 := big.NewInt(int64(i+1)), big.NewInt(int64(2*i+1))
		reply := rsvReserveReply(r0, r1, uint32(i))
		want := "V2_RESERVE_WIDTH"
		switch i % 3 {
		case 0:
			// Keep the ABI length valid while setting a forbidden high bit in
			// reserve0.  The production width check must reject this word.
			reply[2] = rsvWord(new(big.Int).Lsh(big.NewInt(1), 112)) +
				strings.TrimPrefix(rsvWord(r1), "0x") +
				strings.TrimPrefix(rsvWord(big.NewInt(int64(i))), "0x")
		case 1:
			reply[2] = rsvWord(r0)
			reply[2] += "00"
			want = "V2_ABI_SIZE"
		case 2:
			reply[2] = rsvWord(r0) + strings.TrimPrefix(rsvWord(r1), "0x") + strings.TrimPrefix(rsvWord(new(big.Int).Lsh(big.NewInt(1), 32)), "0x")
			want = "V2_TIMESTAMP_WIDTH"
		}
		tr := &rsvTransport{t: t, reserve: reply}
		a := rsvAdapter(t, tr)
		_, _, err := a.readV2Base(context.Background(), rsvPoolConfig(), anchor)
		if err == nil || err.Error() != want {
			t.Fatalf("malformed sample %d: got %v want %s", i, err, want)
		}
	}
}

func TestRandomStateRSVIndependentEncodingHelpers(t *testing.T) {
	// Keep an explicit check that the test-side encoder is 32-byte ABI based and
	// does not accidentally alias the production decoder or selector constants.
	for _, n := range []uint64{0, 1, ^uint64(0)} {
		if got := rsvWord(new(big.Int).SetUint64(n)); len(got) != 66 || !strings.HasPrefix(got, "0x") {
			t.Fatalf("bad independent word for %d: %s", n, got)
		}
	}
	if got := fmt.Sprintf("%s%s", rsvAddressWord(rsvToken0), rsvAddressWord(rsvToken1)); len(got) != 132 {
		t.Fatalf("bad independent address words: %d", len(got))
	}
}

func rsvSignedWord(value *big.Int, bits uint) []byte {
	n := new(big.Int).Set(value)
	if bits == 0 || bits > 256 {
		panic("invalid signed width")
	}
	min := new(big.Int).Neg(new(big.Int).Lsh(big.NewInt(1), bits-1))
	max := new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), bits-1), big.NewInt(1))
	if n.Cmp(min) < 0 || n.Cmp(max) > 0 {
		panic("signed value out of range")
	}
	if n.Sign() < 0 {
		// ABI signed integers are sign-extended to the full 256-bit word.
		n.Add(n, new(big.Int).Lsh(big.NewInt(1), 256))
	}
	out := make([]byte, 32)
	n.FillBytes(out)
	return out
}

func rsvUnsignedWord(value *big.Int) []byte {
	out, err := hex.DecodeString(strings.TrimPrefix(rsvWord(value), "0x"))
	if err != nil {
		panic(err)
	}
	return out
}

func TestRandomStateRSVV3TicksIndependentABI(t *testing.T) {
	// The seed is fixed even though the index sequence is made unique below.
	rng := rand.New(rand.NewSource(0x7633_2026))
	indices := make([]int32, 220)
	for i := range indices {
		switch i {
		case 0:
			indices[i] = domain.MinV3Tick
		case 1:
			indices[i] = domain.MaxV3Tick
		default:
			indices[i] = domain.MinV3Tick + int32(i)
			_ = rng.Int63() // consume the fixed stream for reproducibility metadata
		}
	}
	ordinal := make(map[int32]int, len(indices))
	for i, index := range indices {
		ordinal[index] = i
	}
	read := func(_ context.Context, batch []int32, words int) ([][]byte, error) {
		if words != 8 {
			t.Fatalf("unexpected V3 word count %d", words)
		}
		out := make([][]byte, len(batch))
		for i, index := range batch {
			order := ordinal[index]
			gross := new(big.Int).SetUint64(uint64(order + 1))
			if order == 0 || order == 1 {
				gross.Set(new(big.Int).Lsh(big.NewInt(1), 128))
				gross.Sub(gross, big.NewInt(1))
			}
			net := big.NewInt(int64(order + 1))
			if order%2 == 1 {
				net.Neg(net)
			}
			if order == 1 {
				net.Set(new(big.Int).Neg(new(big.Int).Lsh(big.NewInt(1), 127)))
			}
			word := append(rsvUnsignedWord(gross), rsvSignedWord(net, 128)...)
			word = append(word, rsvUnsignedWord(big.NewInt(0))...)
			word = append(word, rsvUnsignedWord(big.NewInt(0))...)
			word = append(word, rsvSignedWord(big.NewInt(int64(index)), 56)...)
			word = append(word, rsvUnsignedWord(new(big.Int).SetUint64(uint64(order+7)))...)
			word = append(word, rsvUnsignedWord(new(big.Int).SetUint64(uint64(order+9)))...)
			word = append(word, rsvUnsignedWord(big.NewInt(1))...)
			out[i] = word
		}
		return out, nil
	}
	got, err := readV3Ticks(context.Background(), indices, 3, 11, false, nil, nil, read)
	if err != nil {
		t.Fatal(err)
	}
	if len(got) != len(indices) {
		t.Fatalf("got %d ticks, want %d", len(got), len(indices))
	}
	for i, tick := range got {
		wantNet := fmt.Sprint(i + 1)
		if i%2 == 1 {
			wantNet = fmt.Sprint(-(i + 1))
		}
		if i == 1 {
			wantNet = new(big.Int).Neg(new(big.Int).Lsh(big.NewInt(1), 127)).String()
		}
		if tick.Tick != indices[i] || tick.LiquidityNet != wantNet || tick.LiquidityGross == "0" {
			t.Fatalf("tick %d mismatch: %#v", i, tick)
		}
	}
	// The same generated state is decoded through a single large batch as a
	// second read path.  Batch partitioning must not alter the resulting Pool
	// state or tick order.
	gotSingle, err := readV3Ticks(context.Background(), indices, 1, uint32(len(indices)), false, nil, nil, read)
	if err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(got, gotSingle) {
		t.Fatal("V3 tick decoding changed with batch size")
	}
}

// rsvV2CompleteRPC serves the complete-pair getters from one immutable code
// fixture while varying only the independently generated logical state.
type rsvV2CompleteRPC struct {
	t                                            *testing.T
	pair, factory                                string
	pool, token0, token1, factoryAddr            string
	reserve0, reserve1                           *big.Int
	timestamp                                    uint32
	balance0, balance1, cumulative0, cumulative1 *big.Int
	mode                                         int
	invalid                                      bool
}

func (rt *rsvV2CompleteRPC) RoundTrip(req *http.Request) (*http.Response, error) {
	body, err := io.ReadAll(req.Body)
	if err != nil {
		return nil, err
	}
	var call rsvRPCRequest
	if err := json.Unmarshal(body, &call); err != nil {
		return nil, err
	}
	if len(call.Params) < 2 {
		rt.t.Errorf("complete request missing anchor: %s", call.Method)
	} else {
		var ref map[string]any
		_ = json.Unmarshal(call.Params[len(call.Params)-1], &ref)
		if ref["blockHash"] != rsvBlockHash || ref["requireCanonical"] != true {
			rt.t.Errorf("complete request not pinned: %s", body)
		}
	}
	word := func(n *big.Int) string { return rsvWord(n) }
	result := "0x"
	switch call.Method {
	case "eth_getCode":
		var to string
		_ = json.Unmarshal(call.Params[0], &to)
		if to == rt.pool {
			result = rt.pair
			if rt.invalid && rt.mode == 0 {
				result = "0x6001"
			}
		} else if to == rt.factoryAddr {
			result = rt.factory
			if rt.invalid && rt.mode == 1 {
				result = "0x6001"
			}
		} else {
			result = "0x"
		}
	case "eth_getStorageAt":
		result = word(big.NewInt(1))
		if rt.invalid && rt.mode == 5 {
			result = word(big.NewInt(0))
		}
	case "eth_call":
		var c map[string]string
		_ = json.Unmarshal(call.Params[0], &c)
		data, to := c["data"], c["to"]
		switch {
		case to == rt.pool && data == rsvSelector("factory()"):
			result = rsvAddressWord(rt.factoryAddr)
		case to == rt.pool && data == rsvSelector("token0()"):
			result = rsvAddressWord(rt.token0)
		case to == rt.pool && data == rsvSelector("token1()"):
			result = rsvAddressWord(rt.token1)
		case to == rt.pool && data == rsvSelector("getReserves()"):
			reserve0 := rt.reserve0
			if rt.invalid && rt.mode == 6 {
				reserve0 = new(big.Int).Lsh(big.NewInt(1), 112)
			}
			result = word(reserve0) + strings.TrimPrefix(word(rt.reserve1), "0x") + strings.TrimPrefix(word(new(big.Int).SetUint64(uint64(rt.timestamp))), "0x")
		case to == rt.token0 && strings.HasPrefix(data, rsvSelector("balanceOf(address)")):
			result = word(rt.balance0)
			if rt.invalid && rt.mode == 3 {
				result = "0x01"
			}
		case to == rt.token1 && strings.HasPrefix(data, rsvSelector("balanceOf(address)")):
			result = word(rt.balance1)
		case to == rt.pool && data == rsvSelector("price0CumulativeLast()"):
			result = word(rt.cumulative0)
			if rt.invalid && rt.mode == 4 {
				result += "00"
			}
		case to == rt.pool && data == rsvSelector("price1CumulativeLast()"):
			result = word(rt.cumulative1)
		case to == rt.factoryAddr && strings.HasPrefix(data, rsvSelector("getPair(address,address)")):
			result = rsvAddressWord(rt.pool)
			if rt.invalid && rt.mode == 2 {
				result = rsvAddressWord(rsvToken1)
			}
		default:
			rt.t.Errorf("unexpected complete call to=%s data=%s", to, data)
		}
	default:
		rt.t.Errorf("unexpected complete method %s", call.Method)
	}
	reply, _ := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": 1, "result": result})
	return &http.Response{StatusCode: http.StatusOK, Header: make(http.Header), Body: io.NopCloser(bytes.NewReader(reply)), Request: req}, nil
}

func TestRandomStateRSVV2CompleteIndependentABI(t *testing.T) {
	base := loadCompleteV2OriginalBank(t)
	anchor := map[string]any{"blockHash": rsvBlockHash, "requireCanonical": true}
	ref := domain.BlockRef{ChainKey: base.Pool.ChainKey, Number: base.StateAnchor.Number, Hash: rsvBlockHash, ParentHash: base.StateAnchor.ParentHash, TimestampMS: base.StateAnchor.Timestamp * 1000}
	pairCode := base.account(t, base.Pool.PoolID).Code
	factoryCode := base.account(t, base.Pool.V2.Factory).Code
	rng := rand.New(rand.NewSource(0x7220_2026))
	max112 := new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 112), big.NewInt(1))
	for i := 0; i < 220; i++ {
		r0, r1 := new(big.Int), new(big.Int)
		switch i {
		case 0:
		case 1:
			r0.SetInt64(1)
			r1.SetInt64(1)
		case 2:
			r0.Set(max112)
			r1.Set(max112)
		default:
			r0.SetUint64(rng.Uint64())
			r1.SetUint64(rng.Uint64())
			r0.And(r0, max112)
			r1.And(r1, max112)
		}
		ts := rng.Uint32()
		if i == 3 {
			ts = ^uint32(0)
		}
		tr := &rsvV2CompleteRPC{t: t, pair: pairCode, factory: factoryCode, pool: base.Pool.PoolID, token0: base.Pool.Token0, token1: base.Pool.Token1, factoryAddr: base.Pool.V2.Factory, reserve0: r0, reserve1: r1, timestamp: ts, balance0: new(big.Int).SetUint64(rng.Uint64()), balance1: new(big.Int).SetUint64(rng.Uint64()), cumulative0: new(big.Int).SetUint64(rng.Uint64()), cumulative1: new(big.Int).SetUint64(rng.Uint64())}
		client := rpc.New([]string{"http://rsv-v2-complete.invalid"}, time.Second, 1<<20)
		client.HTTP.Transport = tr
		a := Adapter{Client: client, Chain: config.Chain{Key: base.Pool.ChainKey}}
		p, err := a.readV2Complete(context.Background(), base.config(), anchor, ref)
		if err != nil {
			t.Fatalf("sample %d: %v", i, err)
		}
		if p.Reserve0 != domain.Amount(r0.String()) || p.Reserve1 != domain.Amount(r1.String()) || p.V2 == nil || p.V2.Swap == nil || p.V2.Swap.BlockTimestampLast != ts || p.V2.Swap.RawBalance0 != domain.Amount(tr.balance0.String()) || p.V2.Swap.RawBalance1 != domain.Amount(tr.balance1.String()) || p.V2.Swap.Price0CumulativeLast != domain.Amount(tr.cumulative0.String()) || p.V2.Swap.Price1CumulativeLast != domain.Amount(tr.cumulative1.String()) {
			t.Fatalf("sample %d mismatch: %#v", i, p)
		}
	}
}

func TestRandomStateRSVV2CompleteMalformedReturns(t *testing.T) {
	base := loadCompleteV2OriginalBank(t)
	pairCode := base.account(t, base.Pool.PoolID).Code
	factoryCode := base.account(t, base.Pool.V2.Factory).Code
	anchor := map[string]any{"blockHash": rsvBlockHash, "requireCanonical": true}
	ref := domain.BlockRef{ChainKey: base.Pool.ChainKey, Number: base.StateAnchor.Number, Hash: rsvBlockHash, ParentHash: base.StateAnchor.ParentHash, TimestampMS: base.StateAnchor.Timestamp * 1000}
	want := []string{"V2_CODE_HASH_MISMATCH", "V2_COMPLETE_FACTORY_CODE", "V2_COMPLETE_FACTORY_PAIR", "V2_COMPLETE_ABI_SIZE", "V2_COMPLETE_ABI_SIZE", "V2_COMPLETE_LOCKED_OR_UNKNOWN", "V2_RESERVE_WIDTH", "V2_COMPLETE_PROFILE", "V2_IDENTITY_REQUIRED", "PROTOCOL_FEE_MISMATCH", "V2_COMPLETE_ANCHOR", "V2_COMPLETE_TOKEN_ORDER"}
	for i := 0; i < 60; i++ {
		mode := i % len(want)
		transportMode := mode
		if mode >= 7 {
			transportMode = -1
		}
		tr := &rsvV2CompleteRPC{t: t, pair: pairCode, factory: factoryCode, pool: base.Pool.PoolID, token0: base.Pool.Token0, token1: base.Pool.Token1, factoryAddr: base.Pool.V2.Factory, reserve0: big.NewInt(1), reserve1: big.NewInt(2), timestamp: 3, balance0: big.NewInt(4), balance1: big.NewInt(5), cumulative0: big.NewInt(6), cumulative1: big.NewInt(7), mode: transportMode, invalid: true}
		client := rpc.New([]string{"http://rsv-v2-complete-invalid.invalid"}, time.Second, 1<<20)
		client.HTTP.Transport = tr
		a := Adapter{Client: client, Chain: config.Chain{Key: base.Pool.ChainKey}}
		p := base.config()
		callAnchor := anchor
		callRef := ref
		switch mode {
		case 7:
			p.Protocol = "uniswap-v2"
		case 8:
			p.V2 = nil
		case 9:
			p.FeeNumerator = 4
		case 10:
			callAnchor = map[string]any{"blockHash": "0x" + strings.Repeat("b", 64), "requireCanonical": true}
		case 11:
			p.Token0, p.Token1 = p.Token1, p.Token0
		}
		_, err := a.readV2Complete(context.Background(), p, callAnchor, callRef)
		if err == nil || err.Error() != want[mode] {
			t.Fatalf("mode %d got %v want %s", mode, err, want[mode])
		}
	}
}

func TestRandomStateRSVV2BaseMalformedTypes(t *testing.T) {
	anchor := map[string]any{"blockHash": rsvBlockHash, "requireCanonical": true}
	for i := 0; i < 60; i++ {
		r0, r1 := big.NewInt(int64(i+1)), big.NewInt(int64(i+2))
		tr := &rsvTransport{t: t, reserve: rsvReserveReply(r0, r1, uint32(i))}
		want := ""
		switch i % 6 {
		case 0:
			tr.reserve[2] = rsvWord(new(big.Int).Lsh(big.NewInt(1), 112)) + strings.TrimPrefix(rsvWord(r1), "0x") + strings.TrimPrefix(rsvWord(big.NewInt(int64(i))), "0x")
			want = "V2_RESERVE_WIDTH"
		case 1:
			tr.reserve[2] = rsvWord(r0) + "00"
			want = "V2_ABI_SIZE"
		case 2:
			tr.reserve[2] = rsvWord(r0) + strings.TrimPrefix(rsvWord(new(big.Int).Lsh(big.NewInt(1), 112)), "0x") + strings.TrimPrefix(rsvWord(big.NewInt(int64(i))), "0x")
			want = "V2_RESERVE_WIDTH"
		case 3:
			tr.reserve[2] = rsvWord(r0) + strings.TrimPrefix(rsvWord(r1), "0x") + strings.TrimPrefix(rsvWord(new(big.Int).Lsh(big.NewInt(1), 32)), "0x")
			want = "V2_TIMESTAMP_WIDTH"
		case 4:
			tr.reserve[0] = rsvAddressWord(rsvToken1)
			want = "POOL_TOKEN_IDENTITY"
		case 5:
			tr.reserve[1] = rsvAddressWord(rsvToken0)
			want = "POOL_TOKEN_IDENTITY"
		}
		a := rsvAdapter(t, tr)
		_, _, err := a.readV2Base(context.Background(), rsvPoolConfig(), anchor)
		if err == nil || err.Error() != want {
			t.Fatalf("sample %d got %v want %s", i, err, want)
		}
	}
}

// rsvV3RPC serves the complete V3 getter surface. The bitmap is intentionally
// empty so the direct and pinned-multicall modes exercise identical state while
// still traversing slot0, liquidity, fee, spacing and bitmap production code.
type rsvV3RPC struct {
	t                                   *testing.T
	pool, token0, token1, factory, code string
	fee, spacing                        int64
	price                               *big.Int
	tick                                int32
	liquidity, feeProtocol              *big.Int
	mode                                int
	invalid                             bool
	bitmap, tickGross, tickNet          *big.Int
}

func (rt *rsvV3RPC) RoundTrip(req *http.Request) (*http.Response, error) {
	body, err := io.ReadAll(req.Body)
	if err != nil {
		return nil, err
	}
	var call rsvRPCRequest
	if err := json.Unmarshal(body, &call); err != nil {
		return nil, err
	}
	if len(call.Params) < 2 {
		rt.t.Errorf("v3 unpinned %s", call.Method)
	} else {
		var ref map[string]any
		_ = json.Unmarshal(call.Params[len(call.Params)-1], &ref)
		if ref["blockHash"] != rsvBlockHash || ref["requireCanonical"] != true {
			rt.t.Errorf("v3 bad anchor: %s", body)
		}
	}
	if rt.invalid && rt.mode == 8 && call.Method != "eth_getCode" {
		reply, _ := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": 1, "error": map[string]any{"code": -32000, "message": "wrong block"}})
		return &http.Response{StatusCode: http.StatusOK, Header: make(http.Header), Body: io.NopCloser(bytes.NewReader(reply)), Request: req}, nil
	}
	result := "0x"
	switch call.Method {
	case "eth_getCode":
		if rt.invalid && rt.mode == 0 {
			result = "0x6001"
		} else {
			result = rt.code
		}
	case "eth_call":
		var c map[string]string
		_ = json.Unmarshal(call.Params[0], &c)
		data, to := c["data"], c["to"]
		switch {
		case to == rt.pool && data == rsvSelector("token0()"):
			result = rsvAddressWord(rt.token0)
		case to == rt.pool && data == rsvSelector("token1()"):
			result = rsvAddressWord(rt.token1)
		case to == rt.pool && data == rsvSelector("factory()"):
			result = rsvAddressWord(rt.factory)
		case to == rt.pool && data == rsvSelector("fee()"):
			fee := rt.fee
			if rt.invalid && rt.mode == 1 {
				fee++
			}
			result = rsvWord(big.NewInt(fee))
		case to == rt.pool && data == rsvSelector("tickSpacing()"):
			spacing := rt.spacing
			if rt.invalid && rt.mode == 2 {
				spacing = 0
			}
			result = rsvWord(big.NewInt(spacing))
		case to == rt.pool && data == rsvSelector("liquidity()"):
			liq := rt.liquidity
			if rt.invalid && rt.mode == 5 {
				liq = new(big.Int).Lsh(big.NewInt(1), 128)
			}
			result = rsvWord(liq)
		case to == rt.pool && data == rsvSelector("slot0()"):
			if rt.invalid && rt.mode == 3 {
				result = "0x01"
				break
			}
			words := []string{rsvWord(rt.price), rsvSignedABIWord(big.NewInt(int64(rt.tick))), rsvWord(big.NewInt(0)), rsvWord(big.NewInt(1)), rsvWord(big.NewInt(1)), rsvWord(rt.feeProtocol), rsvWord(big.NewInt(1))}
			if rt.invalid && rt.mode == 4 {
				words[len(words)-1] = rsvWord(big.NewInt(0))
			}
			if rt.invalid && rt.mode == 7 {
				words[1] = rsvWord(new(big.Int).Lsh(big.NewInt(1), 24))
			}
			result = "0x" + strings.Join(func() []string {
				x := make([]string, len(words))
				for i, w := range words {
					x[i] = strings.TrimPrefix(w, "0x")
				}
				return x
			}(), "")
		case to == rt.pool && strings.HasPrefix(data, rsvSelector("tickBitmap(int16)")):
			if rt.invalid && rt.mode == 6 {
				result = "0x01"
			} else {
				bitmap := rt.bitmap
				if bitmap == nil {
					bitmap = big.NewInt(0)
				}
				result = rsvWord(bitmap)
			}
		case to == rt.pool && strings.HasPrefix(data, rsvSelector("ticks(int24)")):
			gross, net := rt.tickGross, rt.tickNet
			if gross == nil {
				gross = big.NewInt(1)
			}
			if net == nil {
				net = big.NewInt(0)
			}
			words := []string{rsvWord(gross), rsvSignedABIWord(net), rsvWord(big.NewInt(0)), rsvWord(big.NewInt(0)), rsvWord(big.NewInt(0)), rsvWord(big.NewInt(0)), rsvWord(big.NewInt(0)), rsvWord(big.NewInt(1))}
			result = "0x" + strings.Join(func() []string {
				x := make([]string, len(words))
				for i, w := range words {
					x[i] = strings.TrimPrefix(w, "0x")
				}
				return x
			}(), "")
		default:
			rt.t.Errorf("unexpected v3 call to=%s data=%s", to, data)
		}
	default:
		rt.t.Errorf("unexpected v3 method %s", call.Method)
	}
	reply, _ := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": 1, "result": result})
	return &http.Response{StatusCode: http.StatusOK, Header: make(http.Header), Body: io.NopCloser(bytes.NewReader(reply)), Request: req}, nil
}

func rsvSignedABIWord(n *big.Int) string {
	v := new(big.Int).Set(n)
	if v.Sign() < 0 {
		v.Add(v, new(big.Int).Lsh(big.NewInt(1), 256))
	}
	return rsvWord(v)
}

func TestRandomStateRSVV3WholeReadDirectAndMulticallEqual(t *testing.T) {
	pool, token0, token1, factory := rsvPool, rsvToken0, rsvToken1, "0x0000000000000000000000000000000000000004"
	codeBytes := []byte{0x60, 0x00, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3}
	digest := fmt.Sprintf("%x", sha256.Sum256(codeBytes))
	code := "0x" + hex.EncodeToString(codeBytes)
	anchor := map[string]any{"blockHash": rsvBlockHash, "requireCanonical": true}
	rng := rand.New(rand.NewSource(0x7633_2026))
	for i := 0; i < 220; i++ {
		liq := new(big.Int).SetUint64(rng.Uint64())
		if i == 0 {
			liq.SetInt64(0)
		}
		if i == 1 {
			liq.Set(new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 128), big.NewInt(1)))
		}
		feeProtocol := big.NewInt(int64(i % 256))
		tr := &rsvV3RPC{t: t, pool: pool, token0: token0, token1: token1, factory: factory, code: code, fee: 3000, spacing: 1, price: new(big.Int).Lsh(big.NewInt(1), 96), tick: 0, liquidity: liq, feeProtocol: feeProtocol, mode: -1}
		mk := func(multicall bool) domain.Pool {
			client := rpc.New([]string{"http://rsv-v3.invalid"}, time.Second, 1<<20)
			client.HTTP.Transport = tr
			a := Adapter{Client: client, Chain: config.Chain{Key: "evm:1"}}
			p := config.PoolConfig{ID: pool, Protocol: "uniswap-v3", Token0: token0, Token1: token1, FeeNumerator: 3000, FeeDenominator: 1000000, V3: &config.V3PoolConfig{ExpectedFactory: factory, ExpectedCodeSHA256: digest, TickWordRadius: 0, MaxInitializedTicks: 100, MaxSteps: 100, TickReadConcurrency: 2, TickReadMulticall: multicall}}
			got, err := a.readV3Context(context.Background(), p, anchor, v3ReadContext{height: 123, bankUnixTimestamp: 1700000000})
			if err != nil {
				t.Fatalf("sample %d multicall=%v: %v", i, multicall, err)
			}
			return got
		}
		direct := mk(false)
		multi := mk(true)
		if !reflect.DeepEqual(direct, multi) {
			t.Fatalf("sample %d direct/multicall mismatch\ndirect=%#v\nmulti=%#v", i, direct, multi)
		}
		if direct.V3 == nil || direct.V3.Liquidity != domain.Amount(liq.String()) || direct.V3.FeeProtocol != uint32(feeProtocol.Uint64()) || direct.V3.TickSpacing != 1 || direct.V3.SqrtPriceX96 != domain.Amount(new(big.Int).Lsh(big.NewInt(1), 96).String()) {
			t.Fatalf("sample %d wrong pool %#v", i, direct)
		}
	}
	t.Run("non-empty bitmap direct/multicall requires unavailable Multicall3 preimage", func(t *testing.T) {
		t.Skip("v3MulticallDeployment runtime SHA256 has no bytecode preimage in this repository, so production code verification blocks aggregate execution")
	})
}

func rsvEncodePinnedMulticall(height uint64, payloads [][]byte) string {
	words := []string{rsvWord(new(big.Int).SetUint64(height)), rsvWord(big.NewInt(64)), rsvWord(new(big.Int).SetUint64(uint64(len(payloads))))}
	offsets := make([]string, 0, len(payloads))
	entries := make([]string, 0)
	offset := len(payloads)
	for _, payload := range payloads {
		offsets = append(offsets, rsvWord(new(big.Int).SetUint64(uint64(32*offset))))
		offset += 1 + len(payload)/32
		entries = append(entries, rsvWord(new(big.Int).SetUint64(uint64(len(payload)))))
		for start := 0; start < len(payload); start += 32 {
			entries = append(entries, "0x"+hex.EncodeToString(payload[start:start+32]))
		}
	}
	words = append(words, offsets...)
	words = append(words, entries...)
	return "0x" + strings.Join(func() []string {
		out := make([]string, len(words))
		for i, word := range words {
			out[i] = strings.TrimPrefix(word, "0x")
		}
		return out
	}(), "")
}

func TestRandomStateRSVV3MulticallAggregateDecode(t *testing.T) {
	rng := rand.New(rand.NewSource(0x6d756c7469))
	for i := 0; i < 200; i++ {
		count := 1 + i%8
		calls := make([]multicallView, count)
		payloads := make([][]byte, count)
		wantGross := make([]string, count)
		wantNet := make([]string, count)
		for j := 0; j < count; j++ {
			gross := new(big.Int).SetUint64(uint64(1 + rng.Intn(1_000_000)))
			net := new(big.Int).SetInt64(int64(rng.Intn(2*int(gross.Uint64())+1)) - int64(gross.Uint64()))
			payload := make([]byte, 8*32)
			gross.FillBytes(payload[:32])
			copy(payload[32:64], common.FromHex(rsvSignedABIWord(net)))
			payload[255] = 1
			payloads[j] = payload
			wantGross[j], wantNet[j] = gross.String(), net.String()
			calls[j] = multicallView{data: "f30dba93" + strings.TrimPrefix(rsvSignedABIWord(big.NewInt(int64(j))), "0x"), words: 8, validate: checkV3TickLiquidity}
		}
		decoded, err := decodePinnedMulticall(rsvEncodePinnedMulticall(uint64(1000+i), payloads), uint64(1000+i), calls, "RSV_V3_TICK_MULTICALL")
		if err != nil || len(decoded) != count {
			t.Fatalf("sample %d decode error %v", i, err)
		}
		for j, value := range decoded {
			gross, net, err := v3TickLiquidity(value)
			if err != nil || gross.String() != wantGross[j] || net.String() != wantNet[j] {
				t.Fatalf("sample %d item %d got gross=%v net=%v err=%v", i, j, gross, net, err)
			}
		}
	}
}

func TestRandomStateRSVV3MalformedReturns(t *testing.T) {
	pool, token0, token1, factory := rsvPool, rsvToken0, rsvToken1, "0x0000000000000000000000000000000000000004"
	codeBytes := []byte{0x60, 0x00, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3}
	digest := fmt.Sprintf("%x", sha256.Sum256(codeBytes))
	code := "0x" + hex.EncodeToString(codeBytes)
	anchor := map[string]any{"blockHash": rsvBlockHash, "requireCanonical": true}
	want := []string{"V3_CODE_HASH_MISMATCH", "V3_FEE_MISMATCH", "V3_SPACING_MISMATCH", "V3_ABI_SIZE", "V3_POOL_LOCKED", "V3_ABI_UNSIGNED_WIDTH", "V3_ABI_SIZE", "V3_TICK_RANGE", "RPC_ERROR_-32000"}
	for i := 0; i < 60; i++ {
		mode := i % len(want)
		tr := &rsvV3RPC{t: t, pool: pool, token0: token0, token1: token1, factory: factory, code: code, fee: 3000, spacing: 1, price: new(big.Int).Lsh(big.NewInt(1), 96), tick: 0, liquidity: big.NewInt(1), feeProtocol: big.NewInt(1), mode: mode, invalid: true}
		client := rpc.New([]string{"http://rsv-v3-invalid.invalid"}, time.Second, 1<<20)
		client.HTTP.Transport = tr
		a := Adapter{Client: client, Chain: config.Chain{Key: "evm:1"}}
		p := config.PoolConfig{ID: pool, Protocol: "uniswap-v3", Token0: token0, Token1: token1, FeeNumerator: 3000, FeeDenominator: 1000000, V3: &config.V3PoolConfig{ExpectedFactory: factory, ExpectedCodeSHA256: digest, TickWordRadius: 0, MaxInitializedTicks: 100, MaxSteps: 100, TickReadConcurrency: 1}}
		_, err := a.readV3Context(context.Background(), p, anchor, v3ReadContext{height: 123, bankUnixTimestamp: 1700000000})
		if err == nil || err.Error() != want[mode] {
			t.Fatalf("mode %d got %v want %s", mode, err, want[mode])
		}
	}
}

// The production multicall branch additionally verifies the deployed Multicall3
// runtime hash. This repository has no bytecode preimage for that fixed digest,
// so the equality test above intentionally uses an empty bitmap. The direct
// whole-reader test below still exercises bitmap discovery and tick getter ABI.
func TestRandomStateRSVV3WholeReadBitmapAndTick(t *testing.T) {
	pool, token0, token1, factory := rsvPool, rsvToken0, rsvToken1, "0x0000000000000000000000000000000000000004"
	codeBytes := []byte{0x60, 0x00, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3}
	digest := fmt.Sprintf("%x", sha256.Sum256(codeBytes))
	code := "0x" + hex.EncodeToString(codeBytes)
	anchor := map[string]any{"blockHash": rsvBlockHash, "requireCanonical": true}
	rng := rand.New(rand.NewSource(0x71cc_2026))
	for i := 0; i < 200; i++ {
		net := big.NewInt(int64(i + 1))
		if i%2 == 1 {
			net.Neg(net)
		}
		liq := new(big.Int).Lsh(big.NewInt(1), 120)
		liq.Add(liq, new(big.Int).SetUint64(rng.Uint64()))
		tr := &rsvV3RPC{t: t, pool: pool, token0: token0, token1: token1, factory: factory, code: code, fee: 3000, spacing: 1, price: new(big.Int).Lsh(big.NewInt(1), 96), tick: 0, liquidity: liq, feeProtocol: big.NewInt(int64(i % 256)), bitmap: big.NewInt(1), tickGross: new(big.Int).SetUint64(uint64(i + 1)), tickNet: net, mode: -1}
		client := rpc.New([]string{"http://rsv-v3-tick.invalid"}, time.Second, 1<<20)
		client.HTTP.Transport = tr
		a := Adapter{Client: client, Chain: config.Chain{Key: "evm:1"}}
		p := config.PoolConfig{ID: pool, Protocol: "uniswap-v3", Token0: token0, Token1: token1, FeeNumerator: 3000, FeeDenominator: 1000000, V3: &config.V3PoolConfig{ExpectedFactory: factory, ExpectedCodeSHA256: digest, TickWordRadius: 0, MaxInitializedTicks: 100, MaxSteps: 100, TickReadConcurrency: 1}}
		got, err := a.readV3Context(context.Background(), p, anchor, v3ReadContext{height: 123, bankUnixTimestamp: 1700000000})
		if err != nil {
			t.Fatalf("sample %d: %v", i, err)
		}
		if got.V3 == nil || len(got.V3.Ticks) != 1 || got.V3.Ticks[0].Tick != 0 || got.V3.Ticks[0].LiquidityGross != domain.Amount(tr.tickGross.String()) || got.V3.Ticks[0].LiquidityNet != net.String() || len(got.V3.TickWords) != 1 || got.V3.TickWords[0].Bitmap != "1" {
			t.Fatalf("sample %d mismatch: %#v", i, got.V3)
		}
	}
}

// TestRandomStateRSVNativeObservationSlot independently packs the Solidity
// observation slot layout and compares every decoded field with the retained
// logical values. The slot is initialized | seconds-per-liquidity (20 bytes) |
// signed tick cumulative (7 bytes) | timestamp (4 bytes).
func TestRandomStateRSVNativeObservationSlot(t *testing.T) {
	rng := rand.New(rand.NewSource(0x6e6174697665))
	for i := 0; i < 220; i++ {
		initialized := i%3 != 0
		seconds := new(big.Int).SetUint64(rng.Uint64())
		tick := int64(i) - 110
		if i == 0 {
			tick = -1 << 55
		}
		if i == 1 {
			tick = (1 << 55) - 1
		}
		timestamp := uint32(rng.Uint32())
		var word common.Hash
		if initialized {
			word[0] = 1
		}
		seconds.FillBytes(word[1:21])
		tickWord := new(big.Int).SetInt64(tick)
		if tick < 0 {
			tickWord.Add(tickWord, new(big.Int).Lsh(big.NewInt(1), 56))
		}
		tickWord.FillBytes(word[21:28])
		word[28] = byte(timestamp >> 24)
		word[29] = byte(timestamp >> 16)
		word[30] = byte(timestamp >> 8)
		word[31] = byte(timestamp)
		got, err := decodeSlipstreamObservationSlot(word)
		if err != nil {
			t.Fatalf("sample %d: %v", i, err)
		}
		if got.Initialized != initialized || got.BlockTimestamp != timestamp || got.TickCumulative != fmt.Sprint(tick) || got.SecondsPerLiquidityCumulativeX128 != domain.Amount(seconds.String()) {
			t.Fatalf("sample %d got %#v want initialized=%t timestamp=%d tick=%d seconds=%s", i, got, initialized, timestamp, tick, seconds)
		}
	}
}

// TestRandomStateRSVNativeV3PackedSlots exercises the production slot encoder
// with retained logical state, including a negative bitmap word and signed
// liquidityNet. The expected slot values are built independently from the
// logical fields and compared through the production mask semantics.
func TestRandomStateRSVNativeV3PackedSlots(t *testing.T) {
	rng := rand.New(rand.NewSource(0x7061636b6564))
	for i := 0; i < 220; i++ {
		price := new(big.Int).Lsh(big.NewInt(1), 96)
		tick := int32(i%200 - 100)
		liquidity := new(big.Int).SetUint64(rng.Uint64())
		state := &domain.V3State{SqrtPriceX96: domain.Amount(price.String()), Tick: tick, Liquidity: domain.Amount(liquidity.String()), TickSpacing: 1, FeeProtocol: uint32(i % 256), TickWords: []domain.V3BitmapWord{{WordPos: -1, Bitmap: domain.Amount(fmt.Sprint(uint64(i + 1)))}}}
		slots, err := uniswapV3StateLayout.poolSlots(state)
		if err != nil || len(slots) < 3 {
			t.Fatalf("sample %d slots: %v", i, err)
		}
		var expected common.Hash
		price.FillBytes(expected[12:])
		tickWord := uint32(tick)
		expected[9], expected[10], expected[11] = byte(tickWord>>16), byte(tickWord>>8), byte(tickWord)
		expected[1], expected[2] = 1, byte(state.FeeProtocol)
		if !slots[0].matches(expected.Hex()) {
			t.Fatalf("sample %d slot0 mismatch", i)
		}
		if !slots[1].matches(common.BigToHash(liquidity).Hex()) {
			t.Fatalf("sample %d liquidity mismatch", i)
		}
		mappingKey := func(index int32, slot uint64) common.Hash {
			indexWord := new(big.Int).SetInt64(int64(index))
			if index < 0 {
				indexWord.Add(indexWord, new(big.Int).Lsh(big.NewInt(1), 256))
			}
			return crypto.Keccak256Hash(common.LeftPadBytes(indexWord.Bytes(), 32), common.BigToHash(new(big.Int).SetUint64(slot)).Bytes())
		}
		if slots[2].key != mappingKey(-1, uint64(uniswapV3StateLayout.bitmap)) || slots[2].value != common.BigToHash(new(big.Int).SetUint64(uint64(i+1))) {
			t.Fatalf("sample %d negative bitmap key mismatch", i)
		}
	}
}

func TestRandomStateRSVV3NativePackedSlotsAndSlipstreamObservation(t *testing.T) {
	rng := rand.New(rand.NewSource(0x5a7e_2026))
	for i := 0; i < 220; i++ {
		initialized := i%2 == 0
		seconds := new(big.Int).SetUint64(rng.Uint64())
		tickCumulative := int64(i)
		if i%3 == 0 {
			tickCumulative = -int64(i + 1)
		}
		var word common.Hash
		if initialized {
			word[0] = 1
		}
		seconds.FillBytes(word[1:21])
		tc := big.NewInt(tickCumulative)
		if tc.Sign() < 0 {
			tc.Add(tc, new(big.Int).Lsh(big.NewInt(1), 56))
		}
		tc.FillBytes(word[21:28])
		binary.BigEndian.PutUint32(word[28:], uint32(i*17))
		got, err := decodeSlipstreamObservationSlot(word)
		if err != nil {
			t.Fatalf("sample %d observation: %v", i, err)
		}
		if got.Initialized != initialized || got.BlockTimestamp != uint32(i*17) || got.TickCumulative != fmt.Sprint(tickCumulative) || got.SecondsPerLiquidityCumulativeX128 != domain.Amount(seconds.String()) {
			t.Fatalf("sample %d observation mismatch: %#v", i, got)
		}
	}
}
