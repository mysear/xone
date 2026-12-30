package evm

// This file keeps deterministic, offline boundary tests for the small decoding
// primitives used by all state readers.  Larger protocol readers already have
// independent in-memory transport tests in random_state_*.go.  Ethereum block
// success vectors require a self-consistent go-ethereum header hash and trie
// roots, so this file exercises their malformed-input fail-closed boundary.

import (
	"context"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"math/big"
	"math/rand"
	"strings"
	"testing"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/rlp"
	"xone/chain-parser-go/internal/domain"
)

func stateExtremeWord(n *big.Int) []byte {
	b := make([]byte, 32)
	n.FillBytes(b)
	return b
}

func stateExtremeSignedWord(n *big.Int) []byte {
	mod := new(big.Int).Lsh(big.NewInt(1), 256)
	v := new(big.Int).Set(n)
	if v.Sign() < 0 {
		v.Add(v, mod)
	}
	return stateExtremeWord(v)
}

func stateExtremeMutateWord(base []byte, i int) []byte {
	b := append([]byte(nil), base...)
	switch i % 4 {
	case 0:
		return b[:31]
	case 1:
		b[0] |= 1
		return b
	case 2:
		return append(b, 0)
	default:
		return nil
	}
}

func TestStateExtremeWordBounds(t *testing.T) {
	rng := rand.New(rand.NewSource(0x51a7e2026))
	legal, invalid := 0, 0
	widths := []int{1, 8, 24, 56, 112, 128, 160, 255, 256}
	for i := 0; i < 120; i++ {
		bits := widths[i%len(widths)]
		var n *big.Int
		switch i {
		case 0:
			n = big.NewInt(0)
		case 1:
			n = new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), uint(bits)), big.NewInt(1))
		default:
			n = new(big.Int).Rand(rng, new(big.Int).Lsh(big.NewInt(1), uint(bits)))
		}
		got, err := wordUint(stateExtremeWord(n), bits)
		if err != nil || got.Cmp(n) != 0 {
			t.Fatalf("seed=0x%x sample=%d uint bits=%d got=%v err=%v want=%v", 0x51a7e2026, i, bits, got, err, n)
		}
		legal++
	}
	for i := 0; i < 400; i++ {
		bits := widths[i%len(widths)]
		var bad []byte
		if bits == 256 {
			bad = make([]byte, 31)
		} else {
			bad = stateExtremeWord(new(big.Int).Lsh(big.NewInt(1), uint(bits)))
		}
		if _, err := wordUint(bad, bits); err == nil {
			t.Fatalf("seed=0x%x sample=%d accepted malformed uint bits=%d input=%x", 0x51a7e2026, i, bits, bad)
		}
		invalid++
	}
	if legal < 100 || invalid < 400 {
		t.Fatalf("wordUint counts legal=%d invalid=%d", legal, invalid)
	}

	legal, invalid = 0, 0
	for i := 0; i < 120; i++ {
		bits := widths[i%len(widths)]
		min := new(big.Int).Neg(new(big.Int).Lsh(big.NewInt(1), uint(bits-1)))
		max := new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), uint(bits-1)), big.NewInt(1))
		var n *big.Int
		switch i % 3 {
		case 0:
			n = new(big.Int).Set(min)
		case 1:
			n = new(big.Int).Set(max)
		default:
			n = big.NewInt(int64(i % 17))
		}
		got, err := wordInt(stateExtremeSignedWord(n), bits)
		if err != nil || got.Cmp(n) != 0 {
			t.Fatalf("signed sample=%d bits=%d got=%v err=%v want=%v", i, bits, got, err, n)
		}
		legal++
	}
	for i := 0; i < 400; i++ {
		bits := widths[i%len(widths)]
		if bits == 256 {
			if _, err := wordInt(make([]byte, 31), bits); err == nil {
				t.Fatalf("sample=%d accepted malformed signed length", i)
			}
			invalid++
			continue
		}
		bad := new(big.Int).Lsh(big.NewInt(1), uint(bits-1))
		if bits == 1 {
			// +1 is outside the one-bit signed range [-1, 0].
		} else if i%2 == 0 {
			bad.Neg(bad)
			bad.Sub(bad, big.NewInt(1))
		} else {
			// +2^(bits-1) is one above the positive maximum.
		}
		if _, err := wordInt(stateExtremeSignedWord(bad), bits); err == nil {
			t.Fatalf("sample=%d accepted malformed signed bits=%d input=%x", i, bits, stateExtremeSignedWord(bad))
		}
		invalid++
	}
	if legal < 100 || invalid < 400 {
		t.Fatalf("wordInt counts legal=%d invalid=%d", legal, invalid)
	}
	t.Logf("word bounds legal=%d invalid=%d", legal, invalid)
}

func TestStateExtremeHexAndQuantity(t *testing.T) {
	legal, invalid := 0, 0
	for i := 0; i < 120; i++ {
		n := fmt.Sprintf("%x", i)
		if len(n)%2 != 0 {
			n = "0" + n
		}
		if i%2 == 0 {
			n = strings.Repeat("a", 2*(i%32+1))
		}
		got, err := decodeNodeHex("0x" + n)
		if err != nil || hex.EncodeToString(got) != strings.ToLower(n) {
			t.Fatalf("sample=%d hex got=%x err=%v want=%s", i, got, err, n)
		}
		q, ok := parseNodeHexQuantity("0x" + n)
		if !ok || q == nil {
			t.Fatalf("sample=%d quantity rejected", i)
		}
		legal++
	}
	for i := 0; i < 400; i++ {
		var s string
		switch i % 4 {
		case 0:
			s = "" + strings.Repeat("f", 2*(i%20)+1)
		case 1:
			s = "0X01"
		case 2:
			s = "0x" + strings.Repeat("z", i%17+1)
		default:
			s = "0xg"
		}
		if _, err := decodeNodeHex(s); err == nil {
			t.Fatalf("sample=%d accepted malformed data %q", i, s)
		}
		if _, ok := parseNodeHexQuantity(s); ok {
			t.Fatalf("sample=%d accepted malformed quantity %q", i, s)
		}
		invalid++
	}
	if legal < 100 || invalid < 400 {
		t.Fatalf("hex counts legal=%d invalid=%d", legal, invalid)
	}
	t.Logf("hex quantities legal=%d invalid=%d", legal, invalid)
}

func stateExtremeMulticall(height uint64, payload []byte) string {
	words := [][]byte{stateExtremeWord(new(big.Int).SetUint64(height)), stateExtremeWord(big.NewInt(64)), stateExtremeWord(big.NewInt(1)), stateExtremeWord(big.NewInt(32)), stateExtremeWord(big.NewInt(int64(len(payload))))}
	words = append(words, payload)
	var b []byte
	for _, w := range words {
		b = append(b, w...)
	}
	return "0x" + hex.EncodeToString(b)
}

func TestStateExtremePinnedMulticall(t *testing.T) {
	legal, invalid := 0, 0
	calls := []multicallView{{words: 1}}
	for i := 0; i < 120; i++ {
		payload := stateExtremeWord(new(big.Int).SetUint64(uint64(i)))
		got, err := decodePinnedMulticall(stateExtremeMulticall(uint64(i+1), payload), uint64(i+1), calls, "STATE_EXTREME")
		if err != nil || len(got) != 1 || len(got[0]) != 32 || new(big.Int).SetBytes(got[0]).Uint64() != uint64(i) {
			t.Fatalf("sample=%d multicall got=%x err=%v", i, got, err)
		}
		legal++
	}
	for i := 0; i < 400; i++ {
		payload := stateExtremeWord(big.NewInt(int64(i)))
		base := stateExtremeMulticall(uint64(i+1), payload)
		bad := []byte(base)
		switch i % 4 {
		case 0:
			bad = []byte(base[:len(base)-2])
		case 1:
			bad = []byte(strings.Replace(base, "0000000000000000000000000000000000000000000000000000000000000020", "0000000000000000000000000000000000000000000000000000000000000021", 1))
		case 2:
			bad = []byte(strings.Replace(base, "0000000000000000000000000000000000000000000000000000000000000001", "0000000000000000000000000000000000000000000000000000000000000002", 1))
		default:
			bad = []byte(strings.Replace(base, "0000000000000000000000000000000000000000000000000000000000000001", "0000000000000000000000000000000000000000000000000000000000000000", 1))
		}
		if _, err := decodePinnedMulticall(string(bad), uint64(i+1), calls, "STATE_EXTREME"); err == nil {
			t.Fatalf("sample=%d accepted malformed multicall %s", i, string(bad))
		}
		invalid++
	}
	if legal < 100 || invalid < 400 {
		t.Fatalf("multicall counts legal=%d invalid=%d", legal, invalid)
	}
	t.Logf("pinned multicall legal=%d invalid=%d", legal, invalid)
}

func stateExtremeDeposit(i int) []byte {
	d := opDepositWire{SourceHash: common.HexToHash(fmt.Sprintf("0x%064x", i+1)), From: common.HexToAddress(fmt.Sprintf("0x%040x", i+2)), To: common.HexToAddress(fmt.Sprintf("0x%040x", i+3)).Bytes(), Mint: new(big.Int).SetUint64(uint64(i)), Value: new(big.Int).SetUint64(uint64(i + 1)), Gas: uint64(i), System: i%2 == 0, Data: []byte{byte(i), byte(i >> 8)}}
	b, err := rlp.EncodeToBytes(d)
	if err != nil {
		panic(err)
	}
	return append([]byte{0x7e}, b...)
}

func TestStateExtremeOPDeposit(t *testing.T) {
	legal, invalid := 0, 0
	for i := 0; i < 120; i++ {
		got, err := decodeOPDeposit(stateExtremeDeposit(i))
		wantHash := common.HexToHash(fmt.Sprintf("0x%064x", i+1))
		wantFrom := common.HexToAddress(fmt.Sprintf("0x%040x", i+2))
		wantTo := common.HexToAddress(fmt.Sprintf("0x%040x", i+3)).Bytes()
		if err != nil || got.SourceHash != wantHash || got.From != wantFrom || string(got.To) != string(wantTo) || got.Mint.Uint64() != uint64(i) || got.Value.Uint64() != uint64(i+1) || got.Gas != uint64(i) || got.System != (i%2 == 0) || string(got.Data) != string([]byte{byte(i), byte(i >> 8)}) {
			t.Fatalf("sample=%d deposit got=%#v err=%v", i, got, err)
		}
		legal++
	}
	for i := 0; i < 400; i++ {
		base := stateExtremeDeposit(i)
		bad := append([]byte(nil), base...)
		switch i % 4 {
		case 0:
			bad = bad[:len(bad)-1]
		case 1:
			bad = append(bad, 0)
		case 2:
			bad[0] = 0x7f
		default:
			bad = bad[:1]
		}
		if _, err := decodeOPDeposit(bad); err == nil {
			t.Fatalf("sample=%d accepted malformed deposit %x", i, bad)
		}
		invalid++
	}
	if legal < 100 || invalid < 400 {
		t.Fatalf("deposit counts legal=%d invalid=%d", legal, invalid)
	}
	t.Logf("OP deposit legal=%d invalid=%d", legal, invalid)
}

func stateExtremeV3TickWord(gross, net, cumulative, secondsLiquidity, seconds uint64, flag byte) []byte {
	b := make([]byte, 256)
	new(big.Int).SetUint64(gross).FillBytes(b[:32])
	copy(b[32:64], stateExtremeSignedWord(new(big.Int).SetUint64(net)))
	new(big.Int).SetUint64(cumulative).FillBytes(b[128:160])
	new(big.Int).SetUint64(secondsLiquidity).FillBytes(b[160:192])
	new(big.Int).SetUint64(seconds).FillBytes(b[192:224])
	b[255] = flag
	return b
}

func TestStateExtremeV3Tick(t *testing.T) {
	legal, invalid := 0, 0
	for i := 0; i < 120; i++ {
		gross := uint64(i + 3)
		net := uint64(i + 2)
		b := stateExtremeV3TickWord(gross, net, uint64(i), uint64(i+3), uint64(i+4), 1)
		var oracle domain.V3TickOracle
		got, err := decodeV3Tick(int32(i)-60, b, false, &oracle)
		if err != nil || got.Tick != int32(i)-60 || got.LiquidityGross != domain.Amount(fmt.Sprint(gross)) || got.LiquidityNet != fmt.Sprint(net) || oracle.Tick != int32(i)-60 || oracle.TickCumulativeOutside != fmt.Sprint(i) || oracle.SecondsPerLiquidityOutsideX128 != domain.Amount(fmt.Sprint(i+3)) || oracle.SecondsOutside != uint32(i+4) {
			t.Fatalf("sample=%d tick got=%#v oracle=%#v err=%v", i, got, oracle, err)
		}
		legal++
	}
	for i := 0; i < 400; i++ {
		base := stateExtremeV3TickWord(uint64(i+3), uint64(i+2), uint64(i), uint64(i+3), uint64(i+4), 1)
		bad := append([]byte(nil), base...)
		switch i % 4 {
		case 0:
			bad = bad[:len(bad)-1]
		case 1:
			bad[0] = 1
		case 2:
			bad[224] = 0x80
		default:
			bad[255] = 0
		}
		if _, err := decodeV3Tick(0, bad, false, nil); err == nil {
			t.Fatalf("sample=%d accepted malformed V3 tick %x", i, bad)
		}
		invalid++
	}
	if legal < 100 || invalid < 400 {
		t.Fatalf("V3 tick counts legal=%d invalid=%d", legal, invalid)
	}
	t.Logf("V3 tick legal=%d invalid=%d", legal, invalid)
}

func TestStateExtremeObservationAndBlock(t *testing.T) {
	legal, invalid := 0, 0
	for i := 0; i < 120; i++ {
		var w common.Hash
		w[0] = byte(i % 2)
		w[20] = byte(i + 1)
		tick := new(big.Int).SetInt64(int64(i) - 60)
		if tick.Sign() < 0 {
			tick.Add(tick, new(big.Int).Lsh(big.NewInt(1), 56))
		}
		tick.FillBytes(w[21:28])
		got, err := decodeSlipstreamObservationSlot(w)
		if err != nil || got.Initialized != (i%2 == 1) || got.BlockTimestamp != 0 || got.TickCumulative != fmt.Sprint(i-60) || got.SecondsPerLiquidityCumulativeX128 != domain.Amount(fmt.Sprint(i+1)) {
			t.Fatalf("sample=%d observation got=%#v err=%v", i, got, err)
		}
		legal++
	}
	for i := 0; i < 400; i++ {
		var w common.Hash
		w[0] = 2
		w[1] = byte(i)
		if _, err := decodeSlipstreamObservationSlot(w); err == nil {
			t.Fatalf("sample=%d accepted invalid observation", i)
		}
		invalid++
	}
	if legal < 100 || invalid < 400 {
		t.Fatalf("observation counts legal=%d invalid=%d", legal, invalid)
	}
	t.Logf("observation legal=%d invalid=%d", legal, invalid)

	for i := 0; i < 400; i++ {
		var raw json.RawMessage
		switch i % 4 {
		case 0:
			raw = json.RawMessage("{")
		case 1:
			raw = json.RawMessage(fmt.Sprintf(`{"number":"0x1","hash":"0x00","x":%d}`, i))
		case 2:
			raw = json.RawMessage(`{"number":"0xzz","hash":"0x"}`)
		default:
			raw = json.RawMessage(`{"number":"0x1","hash":"0x" ,"transactions":null}`)
		}
		func() {
			defer func() {
				if r := recover(); r != nil {
					t.Fatalf("block sample=%d panic=%v", i, r)
				}
			}()
			if _, err := decodeEthereumBlock(context.Background(), "latest", raw, 1<<20); err == nil {
				t.Fatalf("block sample=%d accepted malformed input %s", i, raw)
			}
		}()
	}
	t.Logf("ethereum block malformed samples=%d", 400)
}
