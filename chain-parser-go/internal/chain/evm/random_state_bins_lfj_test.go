package evm

// These tests deliberately encode the LFJ view ABI here instead of using any
// production selector, ABI helper, or decoder. The values kept in rsbLFJCase
// are the logical values selected before encoding and are the comparison
// oracle.

import (
	"bytes"
	"context"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"math/big"
	"math/rand"
	"net/http"
	"sort"
	"strings"
	"testing"
	"time"

	"golang.org/x/crypto/sha3"

	"reflect"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

const rsbLFJPool = "0x00000000000000000000000000000000000000f1"
const rsbLFJHash = "0xabababababababababababababababababababababababababababababababab"

type rsbLFJCase struct {
	id           uint32
	x, y, shares *big.Int
	bad          string
	wrongAnchor  bool
	indexed      bool
	storage      map[string]string
}

func rsbSelector(signature string) string {
	h := sha3.NewLegacyKeccak256()
	_, _ = h.Write([]byte(signature))
	return "0x" + hex.EncodeToString(h.Sum(nil)[:4])
}

func rsbWord(n *big.Int) string {
	if n == nil {
		n = new(big.Int)
	}
	return fmt.Sprintf("%064x", n)
}

func rsbWords(values ...*big.Int) string {
	var b strings.Builder
	for _, v := range values {
		b.WriteString(rsbWord(v))
	}
	return "0x" + b.String()
}

func rsbBytes(n *big.Int) []byte {
	b := make([]byte, 32)
	if n != nil {
		n.FillBytes(b)
	}
	return b
}

func rsbAggregate(c *rsbLFJCase, outs [][]byte) string {
	count := len(outs)
	words := make([][]byte, 0, 3+count+2*count)
	words = append(words, rsbBytes(new(big.Int).SetUint64(100)), rsbBytes(big.NewInt(64)), rsbBytes(new(big.Int).SetUint64(uint64(count))))
	offset := count
	for _, out := range outs {
		words = append(words, rsbBytes(new(big.Int).SetUint64(uint64(32*offset))))
		offset += 1 + len(out)/32
	}
	for _, out := range outs {
		words = append(words, rsbBytes(new(big.Int).SetUint64(uint64(len(out)))), out)
	}
	var b strings.Builder
	for _, word := range words {
		b.WriteString(hex.EncodeToString(word))
	}
	return "0x" + b.String()
}

func rsbMapSlot(key uint32, slot uint64) string {
	b := make([]byte, 64)
	new(big.Int).SetUint64(uint64(key)).FillBytes(b[:32])
	new(big.Int).SetUint64(slot).FillBytes(b[32:])
	h := sha3.NewLegacyKeccak256()
	_, _ = h.Write(b)
	return "0x" + hex.EncodeToString(h.Sum(nil))
}

// rsbLFJTransport is an in-memory JSON-RPC endpoint. It rejects all requests
// except the exact getNextNonEmptyBin/getBin/totalSupply calls used by
// readLfjBins and checks the EIP-1898 block binding on every call.
type rsbLFJTransport struct {
	c      *rsbLFJCase
	anchor string
}

func (r *rsbLFJTransport) RoundTrip(req *http.Request) (*http.Response, error) {
	body, err := io.ReadAll(req.Body)
	if err != nil {
		return nil, err
	}
	var q struct {
		ID     int               `json:"id"`
		Method string            `json:"method"`
		Params []json.RawMessage `json:"params"`
	}
	if err := json.Unmarshal(body, &q); err != nil {
		return nil, err
	}
	result := ""
	if q.Method == "eth_getStorageAt" && len(q.Params) == 3 && r.c.indexed {
		var slot string
		if json.Unmarshal(q.Params[1], &slot) != nil {
			return rsbRPCResponse(q.ID, nil, "bad slot"), nil
		}
		var anchor map[string]any
		if json.Unmarshal(q.Params[2], &anchor) != nil || anchor["blockHash"] != r.anchor || anchor["requireCanonical"] != true || r.c.wrongAnchor {
			return rsbRPCResponse(q.ID, nil, "wrong anchor"), nil
		}
		result, ok := r.c.storage[strings.ToLower(slot)]
		if !ok {
			return rsbRPCResponse(q.ID, nil, "unexpected storage slot"), nil
		}
		return rsbRPCResponse(q.ID, result, ""), nil
	}
	if q.Method != "eth_call" || len(q.Params) != 2 {
		return rsbRPCResponse(q.ID, nil, "unexpected method"), nil
	}
	var call map[string]string
	if err := json.Unmarshal(q.Params[0], &call); err != nil {
		return rsbRPCResponse(q.ID, nil, "bad call"), nil
	}
	var anchor map[string]any
	if err := json.Unmarshal(q.Params[1], &anchor); err != nil || anchor["blockHash"] != r.anchor || anchor["requireCanonical"] != true || r.c.wrongAnchor {
		return rsbRPCResponse(q.ID, nil, "wrong anchor"), nil
	}
	data := call["data"]
	if len(data) < 10 {
		return rsbRPCResponse(q.ID, nil, "short data"), nil
	}
	sel, args := data[:10], data[10:]
	if r.c.indexed && strings.EqualFold(call["to"], "0x0000000000000000000000000000000000000c11") {
		var countBig big.Int
		countBig.SetString(data[10+64:10+128], 16)
		count := int(countBig.Int64())
		outs := make([][]byte, count)
		if strings.Contains(data, rsbSelector("getBin(uint24)")[2:]) {
			outs[0] = append(rsbBytes(r.c.x), rsbBytes(r.c.y)...)
			if count > 1 {
				outs[1] = rsbBytes(r.c.shares)
			}
			for i := 2; i < count; i++ {
				outs[i] = rsbBytes(new(big.Int))
			}
		} else {
			for i := range outs {
				outs[i] = rsbBytes(new(big.Int).SetUint64(uint64(r.c.id)))
			}
		}
		return rsbRPCResponse(q.ID, rsbAggregate(r.c, outs), ""), nil
	}
	next := rsbSelector("getNextNonEmptyBin(bool,uint24)")
	getBin := rsbSelector("getBin(uint24)")
	supply := rsbSelector("totalSupply(uint256)")
	switch sel {
	case next:
		if len(args) != 128 {
			return rsbRPCResponse(q.ID, nil, "bad args"), nil
		}
		side := new(big.Int)
		side.SetString(args[:64], 16)
		id := new(big.Int)
		id.SetString(args[64:], 16)
		if r.c.bad == "unknown" {
			return rsbRPCResponse(q.ID, nil, "unexpected selector mutation"), nil
		}
		if side.Sign() == 0 && id.Sign() == 0 {
			result = "0x" + rsbWord(new(big.Int).SetUint64(uint64(r.c.id)))
		} else if side.Sign() != 0 && id.Uint64() == uint64(r.c.id) {
			if r.c.bad == "reverse" {
				result = "0x" + rsbWord(new(big.Int).SetUint64(uint64(r.c.id-1)))
			} else {
				result = "0x" + rsbWord(new(big.Int).SetUint64(0xffffff))
			}
		} else {
			result = "0x" + rsbWord(new(big.Int))
		}
	case getBin:
		if len(args) != 64 {
			return rsbRPCResponse(q.ID, nil, "bad args"), nil
		}
		if r.c.bad == "truncated" {
			result = "0x" + rsbWord(r.c.x)[:20]
		} else if r.c.bad == "extra" {
			result = rsbWords(r.c.x, r.c.y) + rsbWord(new(big.Int))
		} else {
			x, y := r.c.x, r.c.y
			if r.c.bad == "high" {
				x = new(big.Int).Lsh(big.NewInt(1), 128)
			}
			result = rsbWords(x, y)
		}
	case supply:
		if len(args) != 64 {
			return rsbRPCResponse(q.ID, nil, "bad args"), nil
		}
		result = "0x" + rsbWord(r.c.shares)
	default:
		return rsbRPCResponse(q.ID, nil, "unexpected selector"), nil
	}
	return rsbRPCResponse(q.ID, result, ""), nil
}

func rsbRPCResponse(id int, result any, message string) *http.Response {
	if text, ok := result.(string); ok && text != "" && !strings.HasPrefix(text, "0x") {
		result = "0x" + text
	}
	var payload any
	if message != "" {
		payload = map[string]any{"jsonrpc": "2.0", "id": id, "error": map[string]any{"code": -32000, "message": message}}
	} else {
		payload = map[string]any{"jsonrpc": "2.0", "id": id, "result": result}
	}
	b, _ := json.Marshal(payload)
	return &http.Response{StatusCode: 200, Header: make(http.Header), Body: io.NopCloser(bytes.NewReader(b))}
}

func rsbLFJAdapter(c *rsbLFJCase, anchor string) *Adapter {
	client := rpc.New([]string{"http://rsb.invalid"}, 5*time.Second, 1<<20)
	client.HTTP.Transport = &rsbLFJTransport{c: c, anchor: anchor}
	return &Adapter{Client: client}
}

func TestRandomStateLFJBinsIndependentABI(t *testing.T) {
	rng := rand.New(rand.NewSource(0x5eedb1))
	values := make([]rsbLFJCase, 0, 220)
	max128 := new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 128), big.NewInt(1))
	for i := 0; i < 220; i++ {
		pick := func() *big.Int { return new(big.Int).Rand(rng, new(big.Int).Lsh(big.NewInt(1), 128)) }
		c := rsbLFJCase{id: uint32(1 + rng.Intn(0xfffffe)), x: pick(), y: pick(), shares: new(big.Int).Rand(rng, new(big.Int).Lsh(big.NewInt(1), 256))}
		if i == 0 {
			c.x.SetInt64(0)
			c.y.SetInt64(1)
			c.shares.SetInt64(0)
		}
		if i == 1 {
			c.x.Set(max128)
			c.y.Set(max128)
			c.shares.Set(new(big.Int).Lsh(big.NewInt(1), 255))
		}
		values = append(values, c)
	}
	anchor := map[string]any{"blockHash": rsbLFJHash, "requireCanonical": true}
	for i := range values {
		c := &values[i]
		got, err := rsbLFJAdapter(c, rsbLFJHash).readLfjBins(context.Background(), rsbLFJPool, anchor, 1, false, nil)
		if err != nil {
			t.Fatalf("sample %d: %v", i, err)
		}
		want := []domain.LfjBin{{ID: c.id, Reserve0: domain.Amount(c.x.String()), Reserve1: domain.Amount(c.y.String()), TotalShares: domain.Amount(c.shares.String())}}
		if len(got) != 1 || got[0] != want[0] {
			t.Fatalf("sample %d mismatch got=%+v want=%+v", i, got, want)
		}
	}
}

func TestRandomStateLFJBinsRejectsMalformedReturns(t *testing.T) {
	anchor := map[string]any{"blockHash": rsbLFJHash, "requireCanonical": true}
	for _, bad := range []string{"truncated", "extra", "high", "reverse", "anchor", "unknown"} {
		for n := 0; n < 10; n++ {
			c := &rsbLFJCase{id: uint32(100 + n), x: big.NewInt(1), y: big.NewInt(2), shares: big.NewInt(3), bad: bad}
			if bad == "reverse" {
				c.id = uint32(200 + n)
			}
			wantAnchor := rsbLFJHash
			if bad == "anchor" {
				c.wrongAnchor = true
			}
			got, err := rsbLFJAdapter(c, wantAnchor).readLfjBins(context.Background(), rsbLFJPool, anchor, 1, false, nil)
			if err == nil || got != nil {
				t.Fatalf("case %s/%d accepted malformed response", bad, n)
			}
		}
	}
}

func rsbPackField(word *big.Int, offset, width uint, value uint64) *big.Int {
	mask := new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), width), big.NewInt(1))
	clear := new(big.Int).Lsh(new(big.Int).Set(mask), offset)
	word = new(big.Int).AndNot(new(big.Int).Set(word), clear)
	valueBig := new(big.Int).SetUint64(value)
	valueBig.And(valueBig, mask)
	valueBig.Lsh(valueBig, offset)
	return new(big.Int).Or(new(big.Int).Set(word), valueBig)
}

func TestRandomStateLFJOracleSamplesIndependentSlots(t *testing.T) {
	rng := rand.New(rand.NewSource(0x0badf00d))
	for i := 0; i < 220; i++ {
		length := uint64(2 + rng.Intn(14))
		index := uint64(1 + rng.Intn(int(length)))
		parameters := rsbPackField(big.NewInt(0), 216, 16, index)
		slots := map[uint64]domain.Amount{}
		first := new(big.Int).SetUint64(uint64(rng.Int63()))
		first = rsbPackField(first, 0, 16, length)
		next := index%length + 1
		second := new(big.Int).SetUint64(uint64(rng.Int63()))
		second = rsbPackField(second, 0, 16, length)
		slots[11+index-1] = domain.Amount(first.String())
		if next != index {
			slots[11+next-1] = domain.Amount(second.String())
		}
		got, err := readLfjOracleSamples(domain.Amount(parameters.String()), func(slot uint64) (domain.Amount, error) {
			value, ok := slots[slot]
			if !ok {
				return "", fmt.Errorf("missing slot %d", slot)
			}
			return value, nil
		})
		if err != nil || len(got) != 2 || got[0].Index != uint32(index) || got[0].Data != slots[11+index-1] || got[1].Index != uint32(next) || got[1].Data != slots[11+next-1] {
			t.Fatalf("oracle sample %d mismatch index=%d length=%d next=%d keys=%v got=%+v err=%v", i, index, length, next, slots, got, err)
		}
	}
}

func TestRandomStateLFJOracleSamplesRejectZeroLength(t *testing.T) {
	for i := 0; i < 60; i++ {
		index := uint64(1 + i%7)
		parameters := rsbPackField(big.NewInt(0), 216, 16, index)
		_, err := readLfjOracleSamples(domain.Amount(parameters.String()), func(uint64) (domain.Amount, error) {
			return "0", nil
		})
		if err == nil || err.Error() != "LFJ_ORACLE_LENGTH" {
			t.Fatalf("sample %d expected LFJ_ORACLE_LENGTH, got %v", i, err)
		}
	}
}

func TestRandomStateLFJTreeBitmapIndependentBits(t *testing.T) {
	rng := rand.New(rand.NewSource(0x71ee))
	for i := 0; i < 220; i++ {
		bitmap := make([]byte, 32)
		_, _ = rng.Read(bitmap)
		prefix := uint32(rng.Int31n(1 << 16))
		want := make([]uint32, 0)
		for j := 0; j < len(bitmap); j++ {
			word := bitmap[len(bitmap)-1-j]
			for bit := 0; word != 0; bit++ {
				if word&1 != 0 {
					want = append(want, prefix<<8|uint32(j*8+bit))
				}
				word >>= 1
			}
		}
		got, err := appendLfjTreeChildren(nil, prefix, bitmap, len(want)+1)
		if err != nil || len(got) != len(want) {
			t.Fatalf("tree sample %d size got=%d want=%d err=%v", i, len(got), len(want), err)
		}
		for j := range want {
			if got[j] != want[j] {
				t.Fatalf("tree sample %d bit %d got=%d want=%d", i, j, got[j], want[j])
			}
		}
	}
}

func TestRandomStateLFJTreeBitmapBudgetRejects(t *testing.T) {
	bitmap := bytes.Repeat([]byte{0xff}, 32)
	for i := 0; i < 60; i++ {
		_, err := appendLfjTreeChildren(nil, uint32(i), bitmap, i%7)
		if err == nil || err.Error() != "LFJ_TREE_BUDGET_OR_ORDER" {
			t.Fatalf("budget sample %d expected LFJ_TREE_BUDGET_OR_ORDER, got %v", i, err)
		}
	}
}

func rsbBitmapBit(bit int) string {
	b := make([]byte, 32)
	b[31-bit/8] = byte(1 << uint(bit%8))
	return "0x" + hex.EncodeToString(b)
}

func rsbIndexedStorage(id uint32) map[string]string {
	hi, mid, lo := byte(id>>16), byte(id>>8), byte(id)
	index := uint32(hi)<<8 | uint32(mid)
	return map[string]string{
		"0x8":                     rsbBitmapBit(int(hi)),
		rsbMapSlot(uint32(hi), 9): rsbBitmapBit(int(mid)),
		rsbMapSlot(index, 10):     rsbBitmapBit(int(lo)),
	}
}

func TestRandomStateLFJIndexedBinsIndependentTreeAndMulticall(t *testing.T) {
	rng := rand.New(rand.NewSource(0x1de5))
	anchor := map[string]any{"blockHash": rsbLFJHash, "requireCanonical": true}
	for i := 0; i < 200; i++ {
		hi := byte(1 + rng.Intn(254))
		mid := byte(1 + rng.Intn(254))
		lo := byte(1 + rng.Intn(254))
		id := uint32(hi)<<16 | uint32(mid)<<8 | uint32(lo)
		c := &rsbLFJCase{id: id, x: new(big.Int).Rand(rng, new(big.Int).Lsh(big.NewInt(1), 128)), y: new(big.Int).Rand(rng, new(big.Int).Lsh(big.NewInt(1), 128)), shares: new(big.Int).Rand(rng, new(big.Int).Lsh(big.NewInt(1), 256)), indexed: true, storage: rsbIndexedStorage(id)}
		reader := pinnedMulticallReader{client: rsbLFJAdapter(c, rsbLFJHash).Client, address: "0x0000000000000000000000000000000000000c11", pool: rsbLFJPool, anchor: anchor, height: 100}
		got, err := (&Adapter{Client: reader.client}).readLfjIndexedBins(context.Background(), reader, 4)
		if err != nil || len(got) != 1 || got[0].ID != id || got[0].Reserve0 != domain.Amount(c.x.String()) || got[0].Reserve1 != domain.Amount(c.y.String()) || got[0].TotalShares != domain.Amount(c.shares.String()) {
			t.Fatalf("indexed sample %d id=%d got=%+v err=%v", i, id, got, err)
		}
	}
}

// rsbLFJWholeTransport answers every request made by readLfj. Static identity
// and getter values come from the pinned bytecode corpus, while all state words
// are independently encoded from rsbLFJWholeState.
type rsbLFJWholeState struct {
	base                   lfjReferenceCase
	params, reserves, fees *big.Int
	active                 uint32
	bins                   []domain.LfjBin
	oracle                 map[uint64]*big.Int
	blockHash              string
	bad                    string
}

type rsbLFJWholeTransport struct {
	s          *rsbLFJWholeState
	deployment map[string]string
}

func rsbLFJWholeTransportResponse(id int, result any, message string) *http.Response {
	return rsbRPCResponse(id, result, message)
}

func (r *rsbLFJWholeTransport) RoundTrip(req *http.Request) (*http.Response, error) {
	body, err := io.ReadAll(req.Body)
	if err != nil {
		return nil, err
	}
	var q struct {
		ID     int               `json:"id"`
		Method string            `json:"method"`
		Params []json.RawMessage `json:"params"`
	}
	if err := json.Unmarshal(body, &q); err != nil {
		return nil, err
	}
	anchorAt := 1
	if q.Method == "eth_getStorageAt" {
		anchorAt = 2
	}
	if len(q.Params) <= anchorAt {
		return rsbLFJWholeTransportResponse(q.ID, nil, "params"), nil
	}
	var anchor map[string]any
	if json.Unmarshal(q.Params[anchorAt], &anchor) != nil || anchor["blockHash"] != r.s.blockHash || anchor["requireCanonical"] != true {
		return rsbLFJWholeTransportResponse(q.ID, nil, "wrong anchor"), nil
	}
	if q.Method == "eth_getCode" {
		var addr string
		_ = json.Unmarshal(q.Params[0], &addr)
		out := ""
		switch strings.ToLower(addr) {
		case strings.ToLower(r.s.base.Config.ID):
			out = r.deployment["pool_code"]
		case strings.ToLower(r.s.base.Config.Lfj.ExpectedImplementation):
			out = r.deployment["implementation_code"]
		case strings.ToLower(r.s.base.Config.Lfj.ExpectedFactory):
			out = r.deployment["factory_code"]
		case strings.ToLower(r.s.base.Config.Token0):
			out = r.deployment["token0_code"]
		case strings.ToLower(r.s.base.Config.Token1):
			out = r.deployment["token1_code"]
		}
		if out == "" {
			out = "0x"
		}
		return rsbLFJWholeTransportResponse(q.ID, out, ""), nil
	}
	if q.Method == "eth_getStorageAt" {
		var slot string
		_ = json.Unmarshal(q.Params[1], &slot)
		var out *big.Int
		switch strings.ToLower(slot) {
		case "0x3":
			out = big.NewInt(1)
			if r.s.bad == "locked" {
				out = big.NewInt(2)
			}
		case "0x4":
			out = r.s.params
		case "0x5":
			out = r.s.reserves
		case "0x6":
			out = r.s.fees
		default:
			if n, ok := new(big.Int).SetString(strings.TrimPrefix(slot, "0x"), 16); ok {
				out = r.s.oracle[n.Uint64()]
			}
		}
		if out == nil {
			return rsbLFJWholeTransportResponse(q.ID, nil, "unknown storage"), nil
		}
		return rsbLFJWholeTransportResponse(q.ID, "0x"+rsbWord(out), ""), nil
	}
	if q.Method != "eth_call" {
		return rsbLFJWholeTransportResponse(q.ID, nil, "unexpected method"), nil
	}
	var call map[string]string
	_ = json.Unmarshal(q.Params[0], &call)
	data := call["data"]
	if len(data) < 10 {
		return rsbLFJWholeTransportResponse(q.ID, nil, "short data"), nil
	}
	sel, args := data[:10], data[10:]
	word := func(n *big.Int) string { return "0x" + rsbWord(n) }
	if sel == rsbSelector("getFactory()") || sel == rsbSelector("getTokenX()") || sel == rsbSelector("getTokenY()") {
		addr := r.s.base.ConfigAddressForSelector(sel)
		if r.s.bad == "identity" {
			addr = r.s.base.Config.Token0
		}
		return rsbLFJWholeTransportResponse(q.ID, "0x"+strings.Repeat("0", 24)+strings.TrimPrefix(addr, "0x"), ""), nil
	}
	switch sel {
	case rsbSelector("getBinStep()"):
		return rsbLFJWholeTransportResponse(q.ID, word(big.NewInt(int64(r.s.base.Config.Lfj.BinStep))), ""), nil
	case rsbSelector("getActiveId()"):
		active := r.s.active
		if r.s.bad == "active" {
			active++
		}
		return rsbLFJWholeTransportResponse(q.ID, word(new(big.Int).SetUint64(uint64(active))), ""), nil
	case rsbSelector("getStaticFeeParameters()"):
		fields := [][2]uint{{0, 16}, {16, 12}, {28, 12}, {40, 14}, {54, 24}, {78, 14}, {92, 20}}
		vals := make([]*big.Int, 0, len(fields))
		for _, f := range fields {
			vals = append(vals, rsbExtract(r.s.params, f[0], f[1]))
		}
		return rsbLFJWholeTransportResponse(q.ID, rsbWords(vals...), ""), nil
	case rsbSelector("getVariableFeeParameters()"):
		fields := [][2]uint{{112, 20}, {132, 20}, {152, 24}, {176, 40}}
		vals := make([]*big.Int, 0, len(fields))
		for _, f := range fields {
			vals = append(vals, rsbExtract(r.s.params, f[0], f[1]))
		}
		return rsbLFJWholeTransportResponse(q.ID, rsbWords(vals...), ""), nil
	case rsbSelector("getReserves()"):
		x, y := rsbSplit128(r.s.reserves)
		fx, fy := rsbSplit128(r.s.fees)
		x.Sub(x, fx)
		y.Sub(y, fy)
		return rsbLFJWholeTransportResponse(q.ID, rsbWords(x, y), ""), nil
	case rsbSelector("getProtocolFees()"):
		x, y := rsbSplit128(r.s.fees)
		return rsbLFJWholeTransportResponse(q.ID, rsbWords(x, y), ""), nil
	case rsbSelector("balanceOf(address)"):
		x, y := rsbSplit128(r.s.reserves)
		if strings.EqualFold(call["to"], r.s.base.Config.Token1) {
			return rsbLFJWholeTransportResponse(q.ID, word(y), ""), nil
		}
		return rsbLFJWholeTransportResponse(q.ID, word(x), ""), nil
	case rsbSelector("getNextNonEmptyBin(bool,uint24)"):
		side, _ := new(big.Int).SetString(args[:64], 16)
		id, _ := new(big.Int).SetString(args[64:], 16)
		next := uint32(0)
		if side.Sign() != 0 {
			next = 0xffffff
		}
		for _, b := range r.s.bins {
			if side.Sign() == 0 && b.ID > uint32(id.Uint64()) {
				next = b.ID
				break
			}
			if side.Sign() != 0 && b.ID < uint32(id.Uint64()) {
				next = b.ID
			}
		}
		return rsbLFJWholeTransportResponse(q.ID, word(new(big.Int).SetUint64(uint64(next))), ""), nil
	case rsbSelector("getBin(uint24)"):
		id, _ := new(big.Int).SetString(args, 16)
		for _, b := range r.s.bins {
			if b.ID == uint32(id.Uint64()) {
				x, _ := new(big.Int).SetString(string(b.Reserve0), 10)
				y, _ := new(big.Int).SetString(string(b.Reserve1), 10)
				if r.s.bad == "truncated" {
					return rsbLFJWholeTransportResponse(q.ID, "0x00", ""), nil
				}
				if r.s.bad == "extra" {
					return rsbLFJWholeTransportResponse(q.ID, rsbWords(x, y)+rsbWord(big.NewInt(0)), ""), nil
				}
				if r.s.bad == "high" {
					x = new(big.Int).Lsh(big.NewInt(1), 128)
				}
				return rsbLFJWholeTransportResponse(q.ID, rsbWords(x, y), ""), nil
			}
		}
		return rsbLFJWholeTransportResponse(q.ID, rsbWords(big.NewInt(0), big.NewInt(0)), ""), nil
	case rsbSelector("totalSupply(uint256)"):
		id, _ := new(big.Int).SetString(args, 16)
		for _, b := range r.s.bins {
			if b.ID == uint32(id.Uint64()) {
				n, _ := new(big.Int).SetString(string(b.TotalShares), 10)
				return rsbLFJWholeTransportResponse(q.ID, word(n), ""), nil
			}
		}
		return rsbLFJWholeTransportResponse(q.ID, word(big.NewInt(0)), ""), nil
	}
	return rsbLFJWholeTransportResponse(q.ID, nil, "unexpected selector"), nil
}

func rsbExtract(word *big.Int, offset, width uint) *big.Int {
	m := new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), width), big.NewInt(1))
	return new(big.Int).And(new(big.Int).Rsh(new(big.Int).Set(word), offset), m)
}
func rsbSplit128(v *big.Int) (*big.Int, *big.Int) {
	mask := new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 128), big.NewInt(1))
	return new(big.Int).And(new(big.Int).Set(v), mask), new(big.Int).Rsh(new(big.Int).Set(v), 128)
}
func (c lfjReferenceCase) ConfigAddressForSelector(sel string) string {
	if sel == rsbSelector("getFactory()") {
		return c.Config.Lfj.ExpectedFactory
	}
	if sel == rsbSelector("getTokenX()") {
		return c.Config.Token0
	}
	return c.Config.Token1
}

func rsbMakeLFJParameters(active uint32, oracle uint64) *big.Int {
	n := rsbPackField(big.NewInt(0), 216, 16, oracle)
	return rsbPackField(n, 232, 24, uint64(active))
}

func rsbMaxLFJParameters(active uint32, oracle uint64) *big.Int {
	n := rsbMakeLFJParameters(active, oracle)
	for _, field := range [][3]uint64{{0, 16, 65535}, {16, 12, 4095}, {28, 12, 4095}, {40, 14, 10000}, {78, 14, 2500}, {112, 20, 1048575}, {132, 20, 1048575}, {152, 24, 16777215}, {176, 40, 1700000000}} {
		n = rsbPackField(n, uint(field[0]), uint(field[1]), field[2])
	}
	return n
}

func rsbWholeLFJExpected(base lfjReferenceCase, s *rsbLFJWholeState, block domain.BlockRef) domain.Pool {
	raw0, raw1 := rsbSplit128(s.reserves)
	fee0, fee1 := rsbSplit128(s.fees)
	state := &domain.LfjState{CodeSHA256: base.Config.Lfj.ExpectedCodeSHA256, Implementation: base.Config.Lfj.ExpectedImplementation,
		ImplementationCodeSHA256: base.Config.Lfj.ExpectedImplementationCodeSHA256, Factory: base.Config.Lfj.ExpectedFactory,
		FactoryCodeSHA256: base.Config.Lfj.ExpectedFactoryCodeSHA256, Token0CodeSHA256: base.Config.Lfj.ExpectedToken0CodeSHA256,
		Token1CodeSHA256: base.Config.Lfj.ExpectedToken1CodeSHA256, BlockHash: block.Hash, BlockNumber: block.Number,
		Timestamp: block.TimestampMS / 1000, BinStep: base.Config.Lfj.BinStep, Parameters: domain.Amount(s.params.String()),
		RawReserve0: domain.Amount(raw0.String()), RawReserve1: domain.Amount(raw1.String()), ProtocolFees0: domain.Amount(fee0.String()), ProtocolFees1: domain.Amount(fee1.String()),
		Bins: append([]domain.LfjBin(nil), s.bins...), MaxBins: base.Config.Lfj.MaxBins, MaxSteps: base.Config.Lfj.MaxSteps}
	first := domain.LfjField(domain.Amount(s.params.String()), 216, 16)
	if sample, ok := s.oracle[10+first]; ok {
		state.OracleSamples = append(state.OracleSamples, domain.LfjOracle{Index: uint32(first), Data: domain.Amount(sample.String())})
	}
	next := first%8 + 1
	if next != first {
		if sample, ok := s.oracle[10+next]; ok {
			state.OracleSamples = append(state.OracleSamples, domain.LfjOracle{Index: uint32(next), Data: domain.Amount(sample.String())})
		}
	}
	return domain.Pool{ChainKey: block.ChainKey, PoolID: base.Config.ID, Protocol: domain.LfjProtocol, Token0: base.Config.Token0, Token1: base.Config.Token1,
		Reserve0: "0", Reserve1: "0", FeeNumerator: 0, FeeDenominator: 1000000000000000000, AdapterVersion: domain.LfjAdapter,
		TokenBehavior: "standard", Lfj: state}
}

func TestRandomStateLFJWholeReadIndependentEncoding(t *testing.T) {
	data := lfjFixture(t)
	base := data.Cases[0]
	block := domain.BlockRef{ChainKey: base.Pool.ChainKey, Number: 100, Hash: rsbLFJHash, TimestampMS: 1700000000000}
	rng := rand.New(rand.NewSource(0x6f9e21))
	zeroCounts := make([]int, 10)
	maxCounts := make([]int, 10)
	nonZeroFees := 0
	activeEmpty, activePresent := 0, 0
	for i := 0; i < 200; i++ {
		active := uint32(2 + rng.Intn(0xfffffc))
		if i == 0 {
			active = 1<<23 - 1
		}
		if i == 1 {
			active = 1<<23 + 1
		}
		oracle := uint64(1 + rng.Intn(8))
		params := big.NewInt(0)
		fields := [][3]uint64{{0, 16, uint64(rng.Intn(1001))}, {16, 12, 0}, {28, 12, uint64(rng.Intn(4096))}, {40, 14, uint64(rng.Intn(10001))}, {54, 24, uint64(rng.Intn(1001))}, {78, 14, uint64(rng.Intn(2501))}, {92, 20, uint64(rng.Intn(1001))}, {112, 20, uint64(rng.Intn(1 << 20))}, {132, 20, uint64(rng.Intn(1 << 20))}, {152, 24, uint64(rng.Intn(1 << 24))}}
		fields[1][2] = uint64(rng.Intn(int(fields[2][2] + 1)))
		maxima := []uint64{65535, 4095, 4095, 10000, 1<<24 - 1, 2500, 1<<20 - 1, 1<<20 - 1, 1<<20 - 1, 1<<24 - 1}
		for j, f := range fields {
			if i >= 50 && i < 100 {
				zeroCounts[j]++
				f[2] = 0
			}
			if i < 50 {
				if j == i%10 {
					maxCounts[j]++
					f[2] = maxima[j]
				} else {
					f[2] = 0
				}
				if i%10 == 1 && j == 2 {
					f[2] = maxima[2]
				}
			}
			fields[j] = f
			params = rsbPackField(params, uint(f[0]), uint(f[1]), f[2])
		}
		if i < 50 && i%10 == 1 {
			params = rsbPackField(params, 28, 12, 4095)
		}
		params = rsbPackField(params, 216, 16, oracle)
		params = rsbPackField(params, 232, 24, uint64(active))
		count := 2 + rng.Intn(7)
		includeActive := i%2 == 0
		if includeActive {
			activePresent++
		} else {
			activeEmpty++
		}
		ids := map[uint32]bool{}
		if includeActive {
			ids[active] = true
		}
		for len(ids) < count {
			delta := uint32(1+rng.Intn(60000)) * 256
			id := active + delta
			if rng.Intn(2) == 0 && active > delta {
				id = active - delta
			}
			if id > 0 && id < 0xffffff {
				ids[id] = true
			}
		}
		ordered := make([]uint32, 0, len(ids))
		for id := range ids {
			ordered = append(ordered, id)
		}
		sort.Slice(ordered, func(a, b int) bool { return ordered[a] < ordered[b] })
		bins := make([]domain.LfjBin, 0, len(ordered))
		for _, id := range ordered {
			x := new(big.Int).Add(new(big.Int).Lsh(big.NewInt(1), 120), new(big.Int).SetUint64(uint64(rng.Intn(1<<20))))
			y := new(big.Int).Add(new(big.Int).Lsh(big.NewInt(1), 120), new(big.Int).SetUint64(uint64(rng.Intn(1<<20))))
			shares := new(big.Int).Add(new(big.Int).Set(x), big.NewInt(1))
			bins = append(bins, domain.LfjBin{ID: id, Reserve0: domain.Amount(x.String()), Reserve1: domain.Amount(y.String()), TotalShares: domain.Amount(shares.String())})
		}
		raw0, raw1 := big.NewInt(0), big.NewInt(0)
		for _, b := range bins {
			x, _ := new(big.Int).SetString(string(b.Reserve0), 10)
			y, _ := new(big.Int).SetString(string(b.Reserve1), 10)
			raw0.Add(raw0, x)
			raw1.Add(raw1, y)
		}
		fee0 := new(big.Int)
		fee1 := new(big.Int)
		if i < 150 {
			fee0.SetUint64(uint64(1 + rng.Intn(100000)))
			fee1.SetUint64(uint64(1 + rng.Intn(100000)))
			nonZeroFees++
		}
		fees := new(big.Int).Add(new(big.Int).Lsh(new(big.Int).Set(fee1), 128), fee0)
		reserves := new(big.Int).Add(new(big.Int).Lsh(new(big.Int).Add(new(big.Int).Set(raw1), fee1), 128), new(big.Int).Add(new(big.Int).Set(raw0), fee0))
		oracle = uint64(1 + rng.Intn(8))
		params = rsbPackField(new(big.Int).Set(params), 216, 16, oracle)
		sample := rsbPackField(big.NewInt(0), 0, 16, uint64(8))
		sample = rsbPackField(sample, 16, 8, uint64(rng.Intn(255)))
		sample = rsbPackField(sample, 24, 40, uint64(1))
		next := oracle%8 + 1
		oracleSlots := map[uint64]*big.Int{10 + oracle: sample}
		if next != oracle {
			oracleSlots[10+next] = rsbPackField(big.NewInt(0), 0, 16, 8)
		}
		s := &rsbLFJWholeState{base: base, params: params, reserves: reserves, fees: fees, active: active, bins: bins, oracle: oracleSlots, blockHash: block.Hash}
		client := rpc.New([]string{"http://rsb.lfj.whole"}, 5*time.Second, 2<<20)
		client.HTTP.Transport = &rsbLFJWholeTransport{s: s, deployment: data.Deployment}
		a := &Adapter{Client: client, Chain: config.Chain{Key: block.ChainKey}}
		anchor := map[string]any{"blockHash": block.Hash, "requireCanonical": true}
		got, err := a.readLfj(context.Background(), base.Config, anchor, block)
		if err != nil {
			t.Fatalf("sample %d: %v", i, err)
		}
		want := rsbWholeLFJExpected(base, s, block)
		if err := want.Validate(); err != nil {
			t.Fatalf("sample %d expected invalid: %v state=%+v", i, err, want.Lfj)
		}
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("sample %d full pool mismatch got=%+v want=%+v", i, got.Lfj, want.Lfj)
		}
	}
	for j := range zeroCounts {
		if zeroCounts[j] < 5 || maxCounts[j] < 5 {
			t.Fatalf("parameter field %d coverage zero=%d max=%d", j, zeroCounts[j], maxCounts[j])
		}
	}
	if nonZeroFees < 150 || activeEmpty < 5 || activePresent < 5 {
		t.Fatalf("coverage fees=%d empty=%d present=%d", nonZeroFees, activeEmpty, activePresent)
	}
}

func TestRandomStateLFJWholeReadRejectsMalformedReturns(t *testing.T) {
	data := lfjFixture(t)
	base := data.Cases[0]
	block := domain.BlockRef{ChainKey: base.Pool.ChainKey, Number: 100, Hash: rsbLFJHash, TimestampMS: 1700000000000}
	rng := rand.New(rand.NewSource(0x1bad5eed))
	wants := map[string]string{"locked": "LFJ_REENTRANCY_STATE", "identity": "LFJ_GETTER_IDENTITY", "active": "LFJ_ACTIVE_ID", "truncated": "STABLE_ABI_SIZE", "extra": "STABLE_ABI_SIZE", "high": "V3_ABI_UNSIGNED_WIDTH"}
	for bad, wantErr := range wants {
		for i := 0; i < 10; i++ {
			active := uint32(100000 + rng.Intn(1000000))
			bins := []domain.LfjBin{{ID: active - 1, Reserve0: domain.Amount(fmt.Sprint(10 + rng.Intn(100))), Reserve1: domain.Amount(fmt.Sprint(20 + rng.Intn(100))), TotalShares: domain.Amount(fmt.Sprint(11 + rng.Intn(100)))}, {ID: active, Reserve0: domain.Amount(fmt.Sprint(30 + rng.Intn(100))), Reserve1: domain.Amount(fmt.Sprint(40 + rng.Intn(100))), TotalShares: domain.Amount(fmt.Sprint(31 + rng.Intn(100)))}}
			reserves := new(big.Int).SetInt64(0)
			for _, b := range bins {
				x, _ := new(big.Int).SetString(string(b.Reserve0), 10)
				y, _ := new(big.Int).SetString(string(b.Reserve1), 10)
				reserves.Add(reserves, x)
				reserves.Add(reserves, new(big.Int).Lsh(y, 128))
			}
			params := rsbMakeLFJParameters(active, 1)
			s := &rsbLFJWholeState{base: base, params: params, reserves: reserves, fees: big.NewInt(0), active: active, bins: bins, oracle: map[uint64]*big.Int{11: rsbPackField(big.NewInt(0), 0, 16, 2), 12: rsbPackField(big.NewInt(0), 0, 16, 2)}, blockHash: block.Hash, bad: bad}
			client := rpc.New([]string{"http://rsb.lfj.bad"}, 5*time.Second, 2<<20)
			client.HTTP.Transport = &rsbLFJWholeTransport{s: s, deployment: data.Deployment}
			a := &Adapter{Client: client, Chain: config.Chain{Key: block.ChainKey}}
			_, err := a.readLfj(context.Background(), base.Config, map[string]any{"blockHash": block.Hash, "requireCanonical": true}, block)
			if err == nil || err.Error() != wantErr {
				t.Fatalf("%s/%d expected %s got %v", bad, i, wantErr, err)
			}
		}
	}
}
