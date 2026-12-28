package evm

import (
	"context"
	"fmt"
	"math/big"
	"math/rand"
	"strings"
	"testing"

	"github.com/ethereum/go-ethereum/crypto"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

// The production scope currently admits these EVM event families. V2 covers
// Uniswap V2, Pancake V2, Sushi V2, Velodrome/Aerodrome V2 and Trident pairs.
// V3 covers Uniswap V3, Pancake V3, Aerodrome/Velodrome Slipstream and LFJ.
// Liquidity facts are Sync/Mint/Burn for pair and concentrated pools. There is
// no Collect decoder in this package, so Collect is deliberately an unrelated
// log and must be ignored. Existing fixed fixtures exercise individual layouts;
// this test supplies independent random encodings and receipt identity checks.

const randomSeed int64 = 0x5eedc0de

// Keep every event signature local to this test. The decoder must agree with
// these independently hashed ABI declarations, rather than with its symbols.
var (
	testV2SwapTopic     = randomTopic("Swap(address,uint256,uint256,uint256,uint256,address)")
	testOPV2SwapTopic   = randomTopic("Swap(address,address,uint256,uint256,uint256,uint256)")
	testV3SwapTopic     = randomTopic("Swap(address,address,int256,int256,uint160,uint128,int24)")
	testPancakeV3Topic  = randomTopic("Swap(address,address,int256,int256,uint160,uint128,int24,uint128,uint128)")
	testLFJV21SwapTopic = randomTopic("Swap(address,address,uint24,bytes32,bytes32,uint24,bytes32,bytes32)")
	testV2SyncTopic     = randomTopic("Sync(uint112,uint112)")
	testSync256Topic    = randomTopic("Sync(uint256,uint256)")
	testPairMintTopic   = randomTopic("Mint(address,uint256,uint256)")
	testPairBurnTopic   = randomTopic("Burn(address,uint256,uint256,address)")
	testOPPairBurnTopic = randomTopic("Burn(address,address,uint256,uint256)")
	testV3MintTopic     = randomTopic("Mint(address,address,int24,int24,uint128,uint256,uint256)")
	testV3BurnTopic     = randomTopic("Burn(address,int24,int24,uint128,uint256,uint256)")
	testCollectTopic    = randomTopic("Collect(address,uint256,uint128,uint128)")
)

func randomTopic(signature string) string { return crypto.Keccak256Hash([]byte(signature)).Hex() }
func randomWord(n *big.Int) string        { return fmt.Sprintf("%064x", n) }
func randomUintWord(n uint64) string      { return fmt.Sprintf("%064x", n) }
func randomBits(r *rand.Rand, bits uint) *big.Int {
	buf := make([]byte, (bits+7)/8)
	for i := range buf {
		buf[i] = byte(r.Intn(256))
	}
	if rem := bits % 8; rem != 0 {
		buf[0] &= byte((1 << rem) - 1)
	}
	return new(big.Int).SetBytes(buf)
}
func boundaryUint256(r *rand.Rand, i int) *big.Int {
	switch i % 6 {
	case 0:
		return big.NewInt(0)
	case 1:
		return big.NewInt(1)
	case 2:
		return new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 64), big.NewInt(1))
	case 3:
		return new(big.Int).Lsh(big.NewInt(1), 64)
	case 4:
		return new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 256), big.NewInt(1))
	default:
		return randomBits(r, 256)
	}
}
func boundarySigned256(r *rand.Rand, i int) *big.Int {
	switch i % 6 {
	case 0:
		return big.NewInt(0)
	case 1:
		return big.NewInt(1)
	case 2:
		return big.NewInt(-1)
	case 3:
		return new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 255), big.NewInt(1))
	case 4:
		return new(big.Int).Neg(new(big.Int).Lsh(big.NewInt(1), 255))
	default:
		n := randomBits(r, 255)
		if i%2 == 0 {
			n.Neg(n)
		}
		return n
	}
}
func boundaryTick(r *rand.Rand, i int) int32 {
	if i%6 < 5 {
		return []int32{-887272, -1, 0, 1, 887272}[i%6]
	}
	return r.Int31n(1774545) - 887272
}
func lfjBoundary128(r *rand.Rand, i int) *big.Int {
	switch i % 5 {
	case 0:
		return big.NewInt(0)
	case 1:
		return big.NewInt(1)
	case 2:
		return new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 64), big.NewInt(1))
	case 3:
		return new(big.Int).Lsh(big.NewInt(1), 64)
	case 4:
		return new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 128), big.NewInt(1))
	default:
		return randomBits(r, 128)
	}
}
func lfjPack128(high, low *big.Int) *big.Int {
	return new(big.Int).Or(new(big.Int).Lsh(new(big.Int).Set(high), 128), low)
}
func boundaryUint(r *rand.Rand, bits uint, i int) *big.Int {
	if i%5 == 0 {
		return big.NewInt(0)
	}
	if i%5 == 1 {
		return big.NewInt(1)
	}
	if i%5 == 2 {
		return new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 64), big.NewInt(1))
	}
	if i%5 == 3 {
		return new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), bits), big.NewInt(1))
	}
	return randomBits(r, bits)
}
func randomSignedWord(n *big.Int) string {
	x := new(big.Int).Set(n)
	if x.Sign() < 0 {
		x.Add(x, new(big.Int).Lsh(big.NewInt(1), 256))
	}
	return randomWord(x)
}
func randomAddressTopic(addr string) string {
	return "0x" + strings.Repeat("0", 24) + strings.TrimPrefix(addr, "0x")
}
func randomAddress(i int) string        { return fmt.Sprintf("0x%040x", i+1) }
func randomData(words ...string) string { return "0x" + strings.Join(words, "") }
func receiptTxSlot(i int) int           { return (i*5 + i/7) % 3 }

func randomBlock() domain.BlockRef {
	return domain.BlockRef{ChainKey: "evm:1", Number: 123456, Hash: "0x" + strings.Repeat("ab", 32), ParentHash: "0x" + strings.Repeat("cd", 32), TimestampMS: 1700000000000}
}
func randomPool(id, protocol string) config.PoolConfig {
	return config.PoolConfig{ID: id, Protocol: protocol, Token0: randomAddress(1000), Token1: randomAddress(1001)}
}
func randomV3Pool(id string) config.PoolConfig {
	return config.PoolConfig{ID: id, Protocol: "uniswap-v3", Token0: randomAddress(1000), Token1: randomAddress(1001), V3: &config.V3PoolConfig{ExpectedFactory: "0x" + strings.Repeat("11", 20), ExpectedCodeSHA256: strings.Repeat("22", 32)}}
}
func randomReceipts(block domain.BlockRef, logs []Log) []Receipt {
	txCount := 3
	out := make([]Receipt, txCount)
	for i := range out {
		tx := fmt.Sprintf("0x%064x", i+1)
		out[i] = Receipt{BlockHash: block.Hash, BlockNumber: fmt.Sprintf("0x%x", block.Number), TxHash: tx, TxIndex: fmt.Sprintf("0x%x", i), Logs: nil}
	}
	for i := range logs {
		tx := receiptTxSlot(i)
		logs[i].BlockHash, logs[i].BlockNumber, logs[i].TxHash, logs[i].TxIndex = block.Hash, fmt.Sprintf("0x%x", block.Number), out[tx].TxHash, out[tx].TxIndex
		out[tx].Logs = append(out[tx].Logs, logs[i])
	}
	return out
}

func TestRandomIndependentSwapABI(t *testing.T) {
	r := rand.New(rand.NewSource(randomSeed))
	block := randomBlock()
	v2Pools := []config.PoolConfig{randomPool(randomAddress(10), "uniswap-v2"), randomPool(randomAddress(11), "uniswap-v2")}
	v3Pools := []config.PoolConfig{randomV3Pool(randomAddress(20)), randomV3Pool(randomAddress(21))}
	var v2Logs, v3Logs []Log
	type want struct {
		pool string
		a    [4]string
	}
	var v2Want, v3Want []want
	sawPositiveTick, sawNegativeTick := false, false
	type v3StateWant struct {
		price, liquidity string
		tick             int32
	}
	var v3States []v3StateWant
	for i := 0; i < 200; i++ {
		pool := v2Pools[i%len(v2Pools)]
		words := [4]*big.Int{boundaryUint256(r, i), boundaryUint256(r, i+1), boundaryUint256(r, i+2), boundaryUint256(r, i+3)}
		a := [4]string{words[0].String(), words[1].String(), words[2].String(), words[3].String()}
		v2Logs = append(v2Logs, Log{Address: pool.ID, Index: fmt.Sprintf("0x%x", i), Topics: []string{testV2SwapTopic, randomAddressTopic(randomAddress(i + 300)), randomAddressTopic(randomAddress(i + 400))}, Data: randomData(randomWord(words[0]), randomWord(words[1]), randomWord(words[2]), randomWord(words[3]))})
		v2Want = append(v2Want, want{pool.ID, a})
	}
	for i := 0; i < 200; i++ {
		pool := v3Pools[i%len(v3Pools)]
		amt0 := boundarySigned256(r, i)
		amt1 := boundarySigned256(r, i+1)
		if amt0.Sign() > 0 && amt1.Sign() > 0 {
			amt1.Neg(amt1)
		}
		if amt0.Sign() < 0 && amt1.Sign() < 0 {
			amt1.Abs(amt1)
		}
		price := boundaryUint(r, 160, i)
		liq := boundaryUint(r, 128, i+1)
		tick := boundaryTick(r, i)
		if tick > 0 {
			sawPositiveTick = true
		}
		if tick < 0 {
			sawNegativeTick = true
		}
		v3Logs = append(v3Logs, Log{Address: pool.ID, Index: fmt.Sprintf("0x%x", i), Topics: []string{testV3SwapTopic, randomAddressTopic(randomAddress(i + 500)), randomAddressTopic(randomAddress(i + 600))}, Data: randomData(randomSignedWord(amt0), randomSignedWord(amt1), randomWord(price), randomWord(liq), randomSignedWord(big.NewInt(int64(tick))))})
		in0, in1, out0, out1 := "0", "0", "0", "0"
		if amt0.Sign() >= 0 {
			in0 = amt0.String()
		} else {
			out0 = new(big.Int).Abs(amt0).String()
		}
		if amt1.Sign() >= 0 {
			in1 = amt1.String()
		} else {
			out1 = new(big.Int).Abs(amt1).String()
		}
		v3Want = append(v3Want, want{pool.ID, [4]string{in0, in1, out0, out1}})
		v3States = append(v3States, v3StateWant{price.String(), liq.String(), tick})
	}
	// Same signatures at an unlisted address and an unrelated Collect event must
	// be ignored by the pool-directory scope.
	v2Logs = append(v2Logs,
		Log{Address: randomAddress(9999), Index: "0x1000", Topics: []string{testV2SwapTopic, randomAddressTopic(randomAddress(1)), randomAddressTopic(randomAddress(2))}, Data: randomData(randomUintWord(1), randomUintWord(0), randomUintWord(0), randomUintWord(2))},
		Log{Address: randomAddress(9998), Index: "0x1001", Topics: []string{testCollectTopic}, Data: "0x"},
	)
	got2, err := decodeSwapFacts(block, randomReceipts(block, v2Logs), v2Pools, domain.LegacyV2SwapDecoder)
	if err != nil {
		t.Fatal(err)
	}
	for i, log := range v3Logs {
		if _, e := decodeSwapFacts(block, randomReceipts(block, []Log{log}), v3Pools, domain.NativeUniswapV3SwapDecoder+domain.CLSwapStateDecoderSuffix); e != nil {
			t.Fatalf("v3 sample %d: %v data=%s", i, e, log.Data)
		}
	}
	got3, err := decodeSwapFacts(block, randomReceipts(block, v3Logs), v3Pools, domain.NativeUniswapV3SwapDecoder+domain.CLSwapStateDecoderSuffix)
	if err != nil {
		t.Fatalf("v3 decode: %v", err)
	}
	if len(got2) != 200 || len(got3) != 200 {
		t.Fatalf("counts v2=%d v3=%d", len(got2), len(got3))
	}
	for i, f := range got2 {
		if f.PoolID != v2Want[i].pool || f.Amount0In != domain.Amount(v2Want[i].a[0]) || f.Amount1In != domain.Amount(v2Want[i].a[1]) || f.Amount0Out != domain.Amount(v2Want[i].a[2]) || f.Amount1Out != domain.Amount(v2Want[i].a[3]) || f.LogIndex != uint64(i) || f.TxIndex != uint64(receiptTxSlot(i)) || f.TxHash != fmt.Sprintf("0x%064x", receiptTxSlot(i)+1) || f.EventID != domain.SwapEventID(block, f.TxIndex, f.LogIndex) {
			t.Fatalf("v2 fact %d mismatch %+v", i, f)
		}
	}
	for i, f := range got3 {
		state := f.Concentrated
		if f.PoolID != v3Want[i].pool || string(f.Amount0In) != v3Want[i].a[0] || string(f.Amount1In) != v3Want[i].a[1] || string(f.Amount0Out) != v3Want[i].a[2] || string(f.Amount1Out) != v3Want[i].a[3] || f.LogIndex != uint64(i) || f.TxHash != fmt.Sprintf("0x%064x", receiptTxSlot(i)+1) || f.EventID != domain.SwapEventID(block, f.TxIndex, f.LogIndex) || state == nil || string(state.SqrtPriceX96) != v3States[i].price || string(state.Liquidity) != v3States[i].liquidity || state.Tick != v3States[i].tick {
			t.Fatalf("v3 fact %d mismatch %+v want=%v", i, f, v3Want[i])
		}
	}
	if !sawPositiveTick || !sawNegativeTick {
		t.Fatal("random ticks did not cover both signs")
	}
}

func TestRandomIndependentProtocolSwapABIs(t *testing.T) {
	r := rand.New(rand.NewSource(randomSeed + 7))
	type protocolWant struct {
		pool             string
		amounts          [4]string
		price, liquidity string
		tick             int32
	}
	makeV3Data := func(i int) (string, protocolWant) {
		a0, a1 := boundarySigned256(r, i), boundarySigned256(r, i+1)
		if a0.Sign() > 0 && a1.Sign() > 0 {
			a1.Neg(a1)
		}
		if a0.Sign() < 0 && a1.Sign() < 0 {
			a1.Abs(a1)
		}
		price := boundaryUint(r, 160, i)
		liq := boundaryUint(r, 128, i+1)
		tick := boundaryTick(r, i)
		amounts := [4]string{"0", "0", "0", "0"}
		if a0.Sign() >= 0 {
			amounts[0] = a0.String()
		} else {
			amounts[2] = new(big.Int).Abs(a0).String()
		}
		if a1.Sign() >= 0 {
			amounts[1] = a1.String()
		} else {
			amounts[3] = new(big.Int).Abs(a1).String()
		}
		return randomData(randomSignedWord(a0), randomSignedWord(a1), randomWord(price), randomWord(liq), randomSignedWord(big.NewInt(int64(tick)))), protocolWant{amounts: amounts, price: price.String(), liquidity: liq.String(), tick: tick}
	}
	makeLogs := func(pool config.PoolConfig, topic string, pancake bool) ([]Log, []protocolWant) {
		logs := make([]Log, 0, 200)
		wants := make([]protocolWant, 0, 200)
		sawFee0, sawFee1 := false, false
		for i := 0; i < 200; i++ {
			data, want := makeV3Data(i)
			want.pool = pool.ID
			if pancake {
				fee0, fee1 := big.NewInt(0), big.NewInt(0)
				if want.amounts[0] != "0" {
					fee0.SetInt64(1)
					sawFee0 = true
				}
				if want.amounts[1] != "0" {
					fee1.SetInt64(1)
					sawFee1 = true
				}
				data += randomData(randomWord(fee0), randomWord(fee1))[2:]
			}
			logs = append(logs, Log{Address: pool.ID, Index: fmt.Sprintf("0x%x", i), Topics: []string{topic, randomAddressTopic(randomAddress(i + 700)), randomAddressTopic(randomAddress(i + 800))}, Data: data})
			wants = append(wants, want)
		}
		if pancake && (!sawFee0 || !sawFee1) {
			t.Fatalf("Pancake protocol fee fields lacked non-zero samples")
		}
		return logs, wants
	}
	code := strings.Repeat("a", 64)
	opBlock := randomBlock()
	opBlock.ChainKey = "evm:8453"
	opPool := config.PoolConfig{ID: randomAddress(150), Protocol: "aerodrome-v2-volatile", Stable: &config.StablePoolConfig{ExpectedFactory: randomAddress(151), ExpectedCodeSHA256: code}, Token0: randomAddress(1000), Token1: randomAddress(1001)}
	opLogs := make([]Log, 0, 200)
	opWant := make([][4]string, 0, 200)
	for i := 0; i < 200; i++ {
		words := [4]*big.Int{boundaryUint256(r, i), boundaryUint256(r, i+1), boundaryUint256(r, i+2), boundaryUint256(r, i+3)}
		opLogs = append(opLogs, Log{Address: opPool.ID, Index: fmt.Sprintf("0x%x", i), Topics: []string{testOPV2SwapTopic, randomAddressTopic(randomAddress(i + 900)), randomAddressTopic(randomAddress(i + 1000))}, Data: randomData(randomWord(words[0]), randomWord(words[1]), randomWord(words[2]), randomWord(words[3]))})
		opWant = append(opWant, [4]string{words[0].String(), words[1].String(), words[2].String(), words[3].String()})
	}
	if got, err := decodeSwapFacts(opBlock, randomReceipts(opBlock, opLogs), []config.PoolConfig{opPool}, domain.NativeOPStackSwapDecoder); err != nil || len(got) != 200 {
		t.Fatalf("OP Stack V2 facts=%d err=%v", len(got), err)
	} else {
		for i, f := range got {
			w := opWant[i]
			if f.PoolID != opPool.ID || string(f.Amount0In) != w[0] || string(f.Amount1In) != w[1] || string(f.Amount0Out) != w[2] || string(f.Amount1Out) != w[3] || f.TxIndex != uint64(receiptTxSlot(i)) || f.LogIndex != uint64(i) || f.TxHash != fmt.Sprintf("0x%064x", receiptTxSlot(i)+1) || f.EventID != domain.SwapEventID(opBlock, f.TxIndex, f.LogIndex) {
				t.Fatalf("OP Stack fact %d mismatch %+v", i, f)
			}
		}
	}
	for _, item := range []struct {
		name    string
		block   domain.BlockRef
		pool    config.PoolConfig
		version string
		topic   string
		fees    bool
	}{
		{"slipstream", func() domain.BlockRef { b := randomBlock(); b.ChainKey = "evm:8453"; return b }(), config.PoolConfig{ID: randomAddress(160), Protocol: "aerodrome-slipstream", V3: &config.V3PoolConfig{ExpectedFactory: randomAddress(161), ExpectedFactoryCodeSHA256: code, ExpectedCodeSHA256: code}, Token0: randomAddress(1000), Token1: randomAddress(1001)}, domain.NativeSlipstreamSwapDecoder, testV3SwapTopic, false},
		{"pancake-v3", func() domain.BlockRef { b := randomBlock(); b.ChainKey = "evm:56"; return b }(), config.PoolConfig{ID: randomAddress(170), Protocol: "pancake-v3", V3: &config.V3PoolConfig{ExpectedFactory: randomAddress(171), ExpectedCodeSHA256: code}, Token0: randomAddress(1000), Token1: randomAddress(1001)}, domain.NativeBNBPancakeSwapDecoder, testPancakeV3Topic, true},
	} {
		logs, wants := makeLogs(item.pool, item.topic, item.fees)
		got, err := decodeSwapFacts(item.block, randomReceipts(item.block, logs), []config.PoolConfig{item.pool}, item.version+domain.CLSwapStateDecoderSuffix)
		if err != nil || len(got) != 200 {
			t.Fatalf("%s facts=%d err=%v", item.name, len(got), err)
		}
		for i, f := range got {
			w := wants[i]
			if f.PoolID != w.pool || string(f.Amount0In) != w.amounts[0] || string(f.Amount1In) != w.amounts[1] || string(f.Amount0Out) != w.amounts[2] || string(f.Amount1Out) != w.amounts[3] || f.TxIndex != uint64(receiptTxSlot(i)) || f.LogIndex != uint64(i) || f.TxHash != fmt.Sprintf("0x%064x", receiptTxSlot(i)+1) || f.EventID != domain.SwapEventID(item.block, f.TxIndex, f.LogIndex) || f.Concentrated == nil || string(f.Concentrated.SqrtPriceX96) != w.price || string(f.Concentrated.Liquidity) != w.liquidity || f.Concentrated.Tick != w.tick {
				t.Fatalf("%s fact %d mismatch %+v want=%+v", item.name, i, f, w)
			}
		}
	}
	lfjBlock := randomBlock()
	lfjBlock.ChainKey = "evm:43114"
	lfjCode := strings.Repeat("b", 64)
	lfjPool := config.PoolConfig{ID: randomAddress(180), Protocol: domain.LfjProtocol, Token0: randomAddress(1000), Token1: randomAddress(1001), Lfj: &config.LfjConfig{ExpectedCodeSHA256: lfjCode, ExpectedFactory: randomAddress(181), ExpectedFactoryCodeSHA256: lfjCode, ExpectedImplementation: randomAddress(182), ExpectedImplementationCodeSHA256: lfjCode}}
	lfjLogs := make([]Log, 0, 200)
	lfjWant := make([][4]string, 0, 200)
	lfjBins := make([]uint32, 0, 200)
	for i := 0; i < 200; i++ {
		// LFJ packs two uint128 values into each bytes32 word. In word 1 the
		// high half is token1 input and the low half is token0 input. In word 2
		// the high half is token1 output and the low half is token0 output.
		binValue := uint32([]uint32{0, 1, 65535, 16777215}[i%4])
		if i%4 == 3 {
			binValue = uint32(r.Uint32() & 0xffffff)
		}
		bin := randomWord(new(big.Int).SetUint64(uint64(binValue)))
		inValue := lfjBoundary128(r, i+1)
		outValue := lfjBoundary128(r, i+2)
		if inValue.Sign() == 0 {
			inValue = big.NewInt(1)
		}
		data := randomData(bin, randomWord(lfjPack128(big.NewInt(0), inValue)), randomWord(lfjPack128(outValue, big.NewInt(0))), randomWord(big.NewInt(0)), randomWord(big.NewInt(0)), randomWord(big.NewInt(0)))
		want := [4]string{inValue.String(), "0", "0", outValue.String()}
		if i%2 == 1 {
			data = randomData(bin, randomWord(lfjPack128(inValue, big.NewInt(0))), randomWord(lfjPack128(big.NewInt(0), outValue)), randomWord(big.NewInt(0)), randomWord(big.NewInt(0)), randomWord(big.NewInt(0)))
			want = [4]string{"0", inValue.String(), outValue.String(), "0"}
		}
		lfjLogs = append(lfjLogs, Log{Address: lfjPool.ID, Index: fmt.Sprintf("0x%x", i), Topics: []string{testLFJV21SwapTopic, randomAddressTopic(randomAddress(i + 1100)), randomAddressTopic(randomAddress(i + 1200))}, Data: data})
		lfjWant = append(lfjWant, want)
		lfjBins = append(lfjBins, binValue)
	}
	if got, err := decodeSwapFacts(lfjBlock, randomReceipts(lfjBlock, lfjLogs), []config.PoolConfig{lfjPool}, domain.AvalancheLFJHistoryDecoder); err != nil || len(got) != 200 {
		t.Fatalf("LFJ facts=%d err=%v", len(got), err)
	} else {
		for i, f := range got {
			w := lfjWant[i]
			bin := lfjBins[i]
			if f.PoolID != lfjPool.ID || string(f.Amount0In) != w[0] || string(f.Amount1In) != w[1] || string(f.Amount0Out) != w[2] || string(f.Amount1Out) != w[3] || f.LFJBinID == nil || *f.LFJBinID != bin || f.TxIndex != uint64(receiptTxSlot(i)) || f.LogIndex != uint64(i) || f.TxHash != fmt.Sprintf("0x%064x", receiptTxSlot(i)+1) || f.EventID != domain.SwapEventID(lfjBlock, f.TxIndex, f.LogIndex) {
				t.Fatalf("LFJ fact %d mismatch %+v", i, f)
			}
		}
	}
}

func TestRandomMixedProtocolReceiptsKeepDirectoryScope(t *testing.T) {
	r := rand.New(rand.NewSource(randomSeed + 17))
	block := randomBlock()
	block.ChainKey = "evm:8453"
	code := strings.Repeat("c", 64)
	opPool := config.PoolConfig{ID: randomAddress(520), Protocol: "aerodrome-v2-volatile", Stable: &config.StablePoolConfig{ExpectedFactory: randomAddress(521), ExpectedCodeSHA256: code}, Token0: randomAddress(1000), Token1: randomAddress(1001)}
	v3Pool := config.PoolConfig{ID: randomAddress(522), Protocol: "uniswap-v3", V3: &config.V3PoolConfig{ExpectedFactory: randomAddress(523), ExpectedCodeSHA256: code}, Token0: randomAddress(1000), Token1: randomAddress(1001)}
	logs := make([]Log, 0, 200)
	wants := make([][4]string, 0, 200)
	for i := 0; i < 100; i++ {
		logs = append(logs, Log{Address: opPool.ID, Index: fmt.Sprintf("0x%x", i*2), Topics: []string{testOPV2SwapTopic, randomAddressTopic(randomAddress(i + 1)), randomAddressTopic(randomAddress(i + 101))}, Data: randomData(randomWord(big.NewInt(1)), randomWord(big.NewInt(0)), randomWord(big.NewInt(0)), randomWord(big.NewInt(2)))})
		wants = append(wants, [4]string{"1", "0", "0", "2"})
		logs = append(logs, Log{Address: v3Pool.ID, Index: fmt.Sprintf("0x%x", i*2+1), Topics: []string{testV3SwapTopic, randomAddressTopic(randomAddress(i + 201)), randomAddressTopic(randomAddress(i + 301))}, Data: randomData(randomSignedWord(big.NewInt(1)), randomSignedWord(big.NewInt(-2)), randomWord(new(big.Int).SetUint64(uint64(r.Intn(100)+1))), randomWord(big.NewInt(1)), randomSignedWord(big.NewInt(-1)))})
		wants = append(wants, [4]string{"1", "0", "0", "2"})
	}
	logs = append(logs, Log{Address: randomAddress(9990), Index: "0x1000", Topics: []string{testV3SwapTopic, randomAddressTopic(randomAddress(1)), randomAddressTopic(randomAddress(2))}, Data: randomData(randomSignedWord(big.NewInt(1)), randomSignedWord(big.NewInt(-2)), randomWord(big.NewInt(1)), randomWord(big.NewInt(1)), randomSignedWord(big.NewInt(-1)))})
	receipts := randomReceipts(block, logs)
	receipts = append(receipts, Receipt{BlockHash: block.Hash, BlockNumber: fmt.Sprintf("0x%x", block.Number), TxHash: fmt.Sprintf("0x%064x", 4), TxIndex: "0x3", Logs: []Log{}})
	got, err := decodeSwapFacts(block, receipts, []config.PoolConfig{opPool, v3Pool}, domain.NativeOPStackSwapDecoder+domain.CLSwapStateDecoderSuffix)
	if err != nil || len(got) != 200 {
		t.Fatalf("mixed facts=%d err=%v", len(got), err)
	}
	for i, f := range got {
		if f.PoolID != opPool.ID && f.PoolID != v3Pool.ID {
			t.Fatalf("unknown pool admitted: %+v", f)
		}
		w := wants[i]
		if string(f.Amount0In) != w[0] || string(f.Amount1In) != w[1] || string(f.Amount0Out) != w[2] || string(f.Amount1Out) != w[3] || f.LogIndex != uint64(i) || f.TxIndex != uint64(receiptTxSlot(i)) || f.TxHash != fmt.Sprintf("0x%064x", receiptTxSlot(i)+1) || f.EventID != domain.SwapEventID(block, f.TxIndex, f.LogIndex) {
			t.Fatalf("mixed fact %d mismatch %+v", i, f)
		}
	}
}

func TestRandomIndependentLiquidityABI(t *testing.T) {
	r := rand.New(rand.NewSource(randomSeed + 1))
	block := randomBlock()
	pool := randomPool(randomAddress(80), "uniswap-v2")
	var logs []Log
	syncN, mintN, burnN := 0, 0, 0
	type liquidityWant struct{ kind, amount0, amount1 string }
	wants := make([]liquidityWant, 0, 600)
	mintTopic := randomTopic("Mint(address,uint256,uint256)")
	burnTopic := randomTopic("Burn(address,uint256,uint256,address)")
	syncTopic := randomTopic("Sync(uint112,uint112)")
	for i := 0; i < 600; i++ {
		idx := fmt.Sprintf("0x%x", i)
		switch i % 3 {
		case 0:
			syncN++
			a0, a1 := randomBits(r, 112), randomBits(r, 112)
			logs = append(logs, Log{Address: pool.ID, Index: idx, Topics: []string{syncTopic}, Data: randomData(randomWord(a0), randomWord(a1))})
			wants = append(wants, liquidityWant{"SYNC", a0.String(), a1.String()})
		case 1:
			mintN++
			a0, a1 := new(big.Int).SetUint64(r.Uint64()), new(big.Int).SetUint64(r.Uint64())
			logs = append(logs, Log{Address: pool.ID, Index: idx, Topics: []string{mintTopic, randomAddressTopic(randomAddress(i + 1))}, Data: randomData(randomWord(a0), randomWord(a1))})
			wants = append(wants, liquidityWant{"MINT", a0.String(), a1.String()})
		case 2:
			burnN++
			a0, a1 := new(big.Int).SetUint64(r.Uint64()), new(big.Int).SetUint64(r.Uint64())
			logs = append(logs, Log{Address: pool.ID, Index: idx, Topics: []string{burnTopic, randomAddressTopic(randomAddress(i + 1)), randomAddressTopic(randomAddress(i + 2))}, Data: randomData(randomWord(a0), randomWord(a1))})
			wants = append(wants, liquidityWant{"BURN", a0.String(), a1.String()})
		}
	}
	logs = append(logs,
		Log{Address: randomAddress(9997), Index: "0x1000", Topics: []string{syncTopic}, Data: randomData(randomWord(big.NewInt(1)), randomWord(big.NewInt(2)))},
		Log{Address: randomAddress(9996), Index: "0x1001", Topics: []string{testCollectTopic}, Data: "0x"},
	)
	facts, err := decodeBlockFacts(context.Background(), block, randomReceipts(block, logs), []config.PoolConfig{pool}, domain.LegacyV2SwapDecoder+domain.PairLiquidityDecoderSuffix)
	if err != nil {
		t.Fatal(err)
	}
	if len(facts.Liquidity) != 600 || syncN != 200 || mintN != 200 || burnN != 200 {
		t.Fatalf("counts facts=%d sync=%d mint=%d burn=%d", len(facts.Liquidity), syncN, mintN, burnN)
	}
	for i, f := range facts.Liquidity {
		if f.LogIndex != uint64(i) || f.TxIndex != uint64(receiptTxSlot(i)) || f.TxHash != fmt.Sprintf("0x%064x", receiptTxSlot(i)+1) || f.EventID != domain.SwapEventID(block, f.TxIndex, f.LogIndex) || f.PoolID != pool.ID || f.Token0 != pool.Token0 || f.Token1 != pool.Token1 || f.Kind != wants[i].kind || string(f.Amount0) != wants[i].amount0 || string(f.Amount1) != wants[i].amount1 {
			t.Fatalf("liquidity %d mismatch %+v", i, f)
		}
	}
}

func TestRandomIndependentCLLiquidityABI(t *testing.T) {
	r := rand.New(rand.NewSource(randomSeed + 2))
	block := randomBlock()
	pool := randomV3Pool(randomAddress(90))
	mintTopic := randomTopic("Mint(address,address,int24,int24,uint128,uint256,uint256)")
	burnTopic := randomTopic("Burn(address,int24,int24,uint128,uint256,uint256)")
	var logs []Log
	type clWant struct {
		kind, amount0, amount1, liquidity string
		lo, hi                            int32
	}
	wants := make([]clWant, 0, 400)
	for i := 0; i < 400; i++ {
		lo, hi := int32(-887220+i%100), int32(-887000+i%100)
		liq := new(big.Int).SetUint64(r.Uint64())
		a0, a1 := new(big.Int).SetUint64(r.Uint64()), new(big.Int).SetUint64(r.Uint64())
		data := randomData(randomAddressTopic(randomAddress(i + 1))[2:], randomWord(liq), randomWord(a0), randomWord(a1))
		topic := mintTopic
		kind := "MINT"
		if i%2 == 1 {
			topic = burnTopic
			kind = "BURN"
			data = randomData(randomWord(liq), randomWord(a0), randomWord(a1))
		}
		wants = append(wants, clWant{kind, a0.String(), a1.String(), liq.String(), lo, hi})
		logs = append(logs, Log{Address: pool.ID, Index: fmt.Sprintf("0x%x", i), Topics: []string{topic, randomAddressTopic(randomAddress(i + 2)), "0x" + randomSignedWord(big.NewInt(int64(lo))), "0x" + randomSignedWord(big.NewInt(int64(hi)))}, Data: data})
	}
	logs = append(logs, Log{Address: randomAddress(9995), Index: "0x2000", Topics: []string{testV3MintTopic, randomAddressTopic(randomAddress(1)), "0x" + randomSignedWord(big.NewInt(-60)), "0x" + randomSignedWord(big.NewInt(60))}, Data: randomData(randomAddressTopic(randomAddress(2))[2:], randomWord(big.NewInt(1)), randomWord(big.NewInt(1)), randomWord(big.NewInt(1)))})
	facts, err := decodeBlockFacts(context.Background(), block, randomReceipts(block, logs), []config.PoolConfig{pool}, domain.NativeUniswapV3SwapDecoder+domain.CLLiquidityDecoderSuffix)
	if err != nil {
		t.Fatal(err)
	}
	if len(facts.Liquidity) != 400 {
		t.Fatalf("cl liquidity count=%d", len(facts.Liquidity))
	}
	for i, f := range facts.Liquidity {
		c := f.Concentrated
		if f.LogIndex != uint64(i) || f.TxIndex != uint64(receiptTxSlot(i)) || f.TxHash != fmt.Sprintf("0x%064x", receiptTxSlot(i)+1) || f.EventID != domain.SwapEventID(block, f.TxIndex, f.LogIndex) || f.PoolID != pool.ID || f.Kind != wants[i].kind || string(f.Amount0) != wants[i].amount0 || string(f.Amount1) != wants[i].amount1 || c == nil || c.Owner != randomAddress(i+2) || c.TickLower != wants[i].lo || c.TickUpper != wants[i].hi || string(c.Liquidity) != wants[i].liquidity {
			t.Fatalf("cl liquidity %d mismatch %+v", i, f)
		}
		if wants[i].kind == "MINT" && f.Sender != randomAddress(i+1) {
			t.Fatalf("cl mint sender %d = %s", i, f.Sender)
		}
	}
}

func TestRandomProtocolLiquidityABIsFields(t *testing.T) {
	code := strings.Repeat("d", 64)
	// OP Stack pair liquidity uses uint256 Sync and a recipient-indexed Burn.
	opBlock := randomBlock()
	opBlock.ChainKey = "evm:8453"
	opPool := config.PoolConfig{ID: randomAddress(610), Protocol: "aerodrome-v2-volatile", Stable: &config.StablePoolConfig{ExpectedFactory: randomAddress(611), ExpectedCodeSHA256: code}, Token0: randomAddress(1000), Token1: randomAddress(1001)}
	opLogs := make([]Log, 0, 600)
	opKinds := make([]string, 0, 600)
	for i := 0; i < 600; i++ {
		amount0, amount1 := randomWord(big.NewInt(int64(i+1))), randomWord(big.NewInt(int64(i+2)))
		switch i % 3 {
		case 0:
			opKinds = append(opKinds, "SYNC")
			opLogs = append(opLogs, Log{Address: opPool.ID, Index: fmt.Sprintf("0x%x", i), Topics: []string{testSync256Topic}, Data: randomData(amount0, amount1)})
		case 1:
			opKinds = append(opKinds, "MINT")
			opLogs = append(opLogs, Log{Address: opPool.ID, Index: fmt.Sprintf("0x%x", i), Topics: []string{testPairMintTopic, randomAddressTopic(randomAddress(i + 1))}, Data: randomData(amount0, amount1)})
		case 2:
			opKinds = append(opKinds, "BURN")
			opLogs = append(opLogs, Log{Address: opPool.ID, Index: fmt.Sprintf("0x%x", i), Topics: []string{testOPPairBurnTopic, randomAddressTopic(randomAddress(i + 1)), randomAddressTopic(randomAddress(i + 2))}, Data: randomData(amount0, amount1)})
		}
	}
	facts, err := decodeBlockFacts(context.Background(), opBlock, randomReceipts(opBlock, opLogs), []config.PoolConfig{opPool}, domain.NativeOPStackSwapDecoder+domain.PairLiquidityDecoderSuffix)
	if err != nil || len(facts.Liquidity) != 600 {
		t.Fatalf("OP liquidity=%d err=%v", len(facts.Liquidity), err)
	}
	for i, f := range facts.Liquidity {
		if f.PoolID != opPool.ID || f.LogIndex != uint64(i) || f.TxIndex != uint64(receiptTxSlot(i)) || f.EventID != domain.SwapEventID(opBlock, f.TxIndex, f.LogIndex) || f.Kind != opKinds[i] || string(f.Amount0) != fmt.Sprint(i+1) || string(f.Amount1) != fmt.Sprint(i+2) {
			t.Fatalf("OP liquidity %d mismatch %+v", i, f)
		}
		if f.Kind == "MINT" && f.Sender != randomAddress(i+1) {
			t.Fatalf("OP mint sender %d=%s", i, f.Sender)
		}
		if f.Kind == "BURN" && (f.Sender != randomAddress(i+1) || f.Recipient != randomAddress(i+2)) {
			t.Fatalf("OP burn parties %d=%s/%s", i, f.Sender, f.Recipient)
		}
	}

	for _, item := range []struct{ name, chain, protocol, version string }{
		{"pancake-v3", "evm:56", "pancake-v3", domain.NativeBNBPancakeSwapDecoder},
		{"slipstream", "evm:8453", "aerodrome-slipstream", domain.NativeSlipstreamSwapDecoder},
	} {
		block := randomBlock()
		block.ChainKey = item.chain
		pool := config.PoolConfig{ID: randomAddress(620 + len(item.name)), Protocol: item.protocol, Token0: randomAddress(1000), Token1: randomAddress(1001), V3: &config.V3PoolConfig{ExpectedFactory: randomAddress(630 + len(item.name)), ExpectedFactoryCodeSHA256: code, ExpectedCodeSHA256: code}}
		logs := make([]Log, 0, 400)
		type expected struct {
			a0, a1, liq   string
			lo, hi        int32
			owner, sender string
		}
		wants := make([]expected, 0, 400)
		r := rand.New(rand.NewSource(randomSeed + int64(len(item.name))))
		for i := 0; i < 400; i++ {
			lo := boundaryTick(r, i)
			hi := lo + 1
			if hi > 887272 {
				lo, hi = 887271, 887272
			}
			liq := boundaryUint(r, 128, i+3)
			a0, a1 := boundaryUint256(r, i+1), boundaryUint256(r, i+2)
			if i%2 == 0 {
				logs = append(logs, Log{Address: pool.ID, Index: fmt.Sprintf("0x%x", i), Topics: []string{testV3MintTopic, randomAddressTopic(randomAddress(i + 1)), "0x" + randomSignedWord(big.NewInt(int64(lo))), "0x" + randomSignedWord(big.NewInt(int64(hi)))}, Data: randomData(randomAddressTopic(randomAddress(i + 2))[2:], randomWord(liq), randomWord(a0), randomWord(a1))})
				wants = append(wants, expected{a0.String(), a1.String(), liq.String(), lo, hi, randomAddress(i + 1), randomAddress(i + 2)})
			} else {
				logs = append(logs, Log{Address: pool.ID, Index: fmt.Sprintf("0x%x", i), Topics: []string{testV3BurnTopic, randomAddressTopic(randomAddress(i + 2)), "0x" + randomSignedWord(big.NewInt(int64(lo))), "0x" + randomSignedWord(big.NewInt(int64(hi)))}, Data: randomData(randomWord(liq), randomWord(a0), randomWord(a1))})
				wants = append(wants, expected{a0.String(), a1.String(), liq.String(), lo, hi, randomAddress(i + 2), ""})
			}
		}
		facts, err := decodeBlockFacts(context.Background(), block, randomReceipts(block, logs), []config.PoolConfig{pool}, item.version+domain.CLLiquidityDecoderSuffix)
		if err != nil || len(facts.Liquidity) != 400 {
			t.Fatalf("%s liquidity=%d err=%v", item.name, len(facts.Liquidity), err)
		}
		for i, f := range facts.Liquidity {
			w := wants[i]
			if f.PoolID != pool.ID || f.LogIndex != uint64(i) || f.TxIndex != uint64(receiptTxSlot(i)) || f.EventID != domain.SwapEventID(block, f.TxIndex, f.LogIndex) || string(f.Amount0) != w.a0 || string(f.Amount1) != w.a1 || f.Concentrated == nil || f.Concentrated.Owner != w.owner || f.Concentrated.TickLower != w.lo || f.Concentrated.TickUpper != w.hi || string(f.Concentrated.Liquidity) != w.liq || f.Sender != w.sender {
				t.Fatalf("%s liquidity %d mismatch %+v", item.name, i, f)
			}
		}
	}

}

func TestRandomReceiptMutationRejectionRules(t *testing.T) {
	r := rand.New(rand.NewSource(randomSeed + 99))
	block := randomBlock()
	counts := map[string]int{}
	decodeSample := func(log Log, pools []config.PoolConfig, version string) error {
		_, err := decodeSwapFacts(block, []Receipt{{TxHash: "0x" + strings.Repeat("01", 32), TxIndex: "0x0", Logs: []Log{log}}}, pools, version)
		return err
	}
	newSample := func() (Log, []config.PoolConfig, string, bool) {
		if r.Intn(2) == 0 {
			pool := randomPool(randomAddress(200+r.Intn(20)), "uniswap-v2")
			log := Log{Address: pool.ID, TxHash: "0x" + strings.Repeat("01", 32), TxIndex: "0x0", Index: fmt.Sprintf("0x%x", r.Intn(1000)), Topics: []string{testV2SwapTopic, randomAddressTopic(randomAddress(r.Intn(500) + 1)), randomAddressTopic(randomAddress(r.Intn(500) + 501))}, Data: randomData(randomWord(boundaryUint256(r, r.Intn(100))), randomWord(big.NewInt(0)), randomWord(big.NewInt(0)), randomWord(boundaryUint256(r, r.Intn(100))))}
			return log, []config.PoolConfig{pool}, domain.LegacyV2SwapDecoder, false
		}
		pool := randomV3Pool(randomAddress(240 + r.Intn(20)))
		log := Log{Address: pool.ID, TxHash: "0x" + strings.Repeat("01", 32), TxIndex: "0x0", Index: fmt.Sprintf("0x%x", r.Intn(1000)), Topics: []string{testV3SwapTopic, randomAddressTopic(randomAddress(r.Intn(500) + 1)), randomAddressTopic(randomAddress(r.Intn(500) + 501))}, Data: randomData(randomSignedWord(big.NewInt(1)), randomSignedWord(big.NewInt(-2)), randomWord(big.NewInt(1)), randomWord(big.NewInt(1)), randomSignedWord(big.NewInt(-1)))}
		return log, []config.PoolConfig{pool}, domain.NativeUniswapV3SwapDecoder + domain.CLSwapStateDecoderSuffix, true
	}
	baseline := func(log Log, pools []config.PoolConfig, version string) {
		if err := decodeSample(log, pools, version); err != nil {
			t.Fatalf("baseline rejected: %v", err)
		}
	}
	for i := 0; i < 30; i++ {
		log, pools, version, _ := newSample()
		baseline(log, pools, version)
		if r.Intn(2) == 0 {
			log.Data += strings.Repeat("00", 32)
		} else {
			log.Data = log.Data[:len(log.Data)-64]
		}
		if decodeSample(log, pools, version) == nil {
			t.Fatal("data length mutation accepted")
		}
		counts["data-length"]++
	}
	for i := 0; i < 30; i++ {
		log, pools, version, _ := newSample()
		baseline(log, pools, version)
		if r.Intn(2) == 0 {
			log.Topics = log.Topics[:len(log.Topics)-1]
		} else {
			log.Topics = append(log.Topics, randomTopic("noise()"))
		}
		if decodeSample(log, pools, version) == nil {
			t.Fatal("topic count mutation accepted")
		}
		counts["topic-count"]++
	}
	for i := 0; i < 30; i++ {
		log, pools, version, _ := newSample()
		baseline(log, pools, version)
		j := 1 + r.Intn(2)
		log.Topics[j] = "0x" + strings.Repeat("ff", 12) + strings.TrimPrefix(randomAddress(r.Intn(1000)+1), "0x")
		if decodeSample(log, pools, version) == nil {
			t.Fatal("address high bits mutation accepted")
		}
		counts["address-padding"]++
	}
	for i := 0; i < 30; i++ {
		log, pools, version, isV3 := newSample()
		if !isV3 {
			i--
			continue
		}
		baseline(log, pools, version)
		words := strings.TrimPrefix(log.Data, "0x")
		log.Data = "0x" + words[:256] + randomSignedWord(new(big.Int).Lsh(big.NewInt(1), 23))
		if decodeSample(log, pools, version) == nil {
			t.Fatal("int24 out of range accepted")
		}
		counts["int24-overflow"]++
	}
	for i := 0; i < 30; i++ {
		log, pools, version, isV3 := newSample()
		if !isV3 {
			i--
			continue
		}
		baseline(log, pools, version)
		words := strings.TrimPrefix(log.Data, "0x")
		log.Data = "0x" + words[:128] + randomWord(new(big.Int).Lsh(big.NewInt(1), 160)) + words[192:]
		if decodeSample(log, pools, version) == nil {
			t.Fatal("uint160 overflow accepted")
		}
		counts["uint160-overflow"]++
	}
	for i := 0; i < 30; i++ {
		log, pools, version, isV3 := newSample()
		if !isV3 {
			i--
			continue
		}
		baseline(log, pools, version)
		words := strings.TrimPrefix(log.Data, "0x")
		log.Data = "0x" + words[:192] + randomWord(new(big.Int).Lsh(big.NewInt(1), 128)) + words[256:]
		if decodeSample(log, pools, version) == nil {
			t.Fatal("uint128 overflow accepted")
		}
		counts["uint128-overflow"]++
	}
	for i := 0; i < 30; i++ {
		pool := randomPool(randomAddress(300+i), "uniswap-v2")
		log := Log{Address: pool.ID, TxHash: "0x" + strings.Repeat("01", 32), TxIndex: "0x0", Index: "0x0", Topics: []string{testV2SyncTopic}, Data: randomData(randomWord(big.NewInt(1)), randomWord(big.NewInt(2)))}
		if _, err := decodeBlockFacts(context.Background(), block, []Receipt{{TxHash: log.TxHash, TxIndex: "0x0", Logs: []Log{log}}}, []config.PoolConfig{pool}, domain.LegacyV2SwapDecoder+domain.PairLiquidityDecoderSuffix); err != nil {
			t.Fatal("sync baseline rejected", err)
		}
		log.Data = randomData(randomWord(new(big.Int).Lsh(big.NewInt(1), 112)), randomWord(big.NewInt(2)))
		if _, err := decodeBlockFacts(context.Background(), block, []Receipt{{TxHash: log.TxHash, TxIndex: "0x0", Logs: []Log{log}}}, []config.PoolConfig{pool}, domain.LegacyV2SwapDecoder+domain.PairLiquidityDecoderSuffix); err == nil {
			t.Fatal("uint112 overflow accepted")
		}
		counts["uint112-overflow"]++
	}
	for _, identityKind := range []string{"tx-hash", "tx-index"} {
		for i := 0; i < 30; i++ {
			log, _, _, _ := newSample()
			raw := blockToRaw(block, 1)
			log.Index = "0x0"
			receipt := Receipt{BlockHash: block.Hash, BlockNumber: raw.Number, TxHash: raw.Transactions[0], TxIndex: "0x0", Logs: []Log{log}}
			log.BlockHash, log.BlockNumber, log.TxHash, log.TxIndex = block.Hash, raw.Number, raw.Transactions[0], "0x0"
			receipt.Logs[0] = log
			if err := ValidateReceipts(raw, []Receipt{receipt}); err != nil {
				t.Fatalf("%s baseline rejected: %v", identityKind, err)
			}
			if identityKind == "tx-hash" {
				receipt.TxHash = fmt.Sprintf("0x%064x", boundaryUint256(r, i+20))
				if receipt.TxHash == raw.Transactions[0] {
					receipt.TxHash = "0x" + strings.Repeat("ff", 32)
				}
			} else {
				receipt.TxIndex = "0x1"
			}
			if err := ValidateReceipts(raw, []Receipt{receipt}); err == nil {
				t.Fatalf("%s mutation accepted", identityKind)
			}
			counts[identityKind]++
		}
	}
	for _, kind := range []string{"removed", "block-hash", "duplicate-index", "descending-index"} {
		for i := 0; i < 30; i++ {
			raw := blockToRaw(block, 1)
			tx := raw.Transactions[0]
			base, pools, version, _ := newSample()
			base.BlockHash, base.BlockNumber, base.TxHash, base.TxIndex, base.Index = block.Hash, raw.Number, tx, "0x0", "0x0"
			baseline(base, pools, version)
			if err := ValidateReceipts(raw, []Receipt{{BlockHash: block.Hash, BlockNumber: raw.Number, TxHash: tx, TxIndex: "0x0", Logs: []Log{base}}}); err != nil {
				t.Fatalf("%s baseline rejected: %v", kind, err)
			}
			logs := []Log{base}
			switch kind {
			case "removed":
				logs[0].Removed = true
			case "block-hash":
				logs[0].BlockHash = fmt.Sprintf("0x%064x", boundaryUint256(r, i+1))
				if logs[0].BlockHash == block.Hash {
					logs[0].BlockHash = "0x" + strings.Repeat("ef", 32)
				}
			case "duplicate-index":
				logs = append(logs, base)
			case "descending-index":
				logs[0].Index = "0x1"
				second := base
				second.Index = "0x0"
				logs = append(logs, second)
			}
			if err := ValidateReceipts(raw, []Receipt{{BlockHash: block.Hash, BlockNumber: raw.Number, TxHash: tx, TxIndex: "0x0", Logs: logs}}); err == nil {
				t.Fatalf("%s mutation accepted", kind)
			}
			counts[kind]++
		}
	}
	if len(counts) != 13 {
		t.Fatalf("mutation categories=%d", len(counts))
	}
	for kind, n := range counts {
		if n != 30 {
			t.Fatalf("mutation %s count=%d", kind, n)
		}
	}
}

func blockToRaw(b domain.BlockRef, txs int) RawBlock {
	out := RawBlock{Number: fmt.Sprintf("0x%x", b.Number), Hash: b.Hash}
	for i := 0; i < txs; i++ {
		out.Transactions = append(out.Transactions, fmt.Sprintf("0x%064x", i+1))
	}
	return out
}
