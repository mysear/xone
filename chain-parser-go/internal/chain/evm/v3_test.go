package evm

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"math/big"
	"net/http"
	"net/http/httptest"
	"os"
	"slices"
	"strings"
	"sync/atomic"
	"testing"
	"time"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

func abiInt(n int64) string {
	v := big.NewInt(n)
	if n < 0 {
		v.Add(v, new(big.Int).Lsh(big.NewInt(1), 256))
	}
	return fmt.Sprintf("%064x", v)
}

func TestV3ReceiptReplayChecksIntermediateEventsBeforeFinalSnapshot(t *testing.T) {
	id := "0x" + strings.Repeat("34", 20)
	party := "0x" + strings.Repeat("0", 24) + strings.Repeat("21", 20)
	start, _ := domain.SqrtRatioAtTick(0)
	after := new(big.Int).Add(start, big.NewInt(1))
	pool := domain.Pool{PoolID: id, Protocol: "uniswap-v3", V3: &domain.V3State{
		SqrtPriceX96: domain.Amount(after.String()), Tick: 0, TickSpacing: 60, Liquidity: "80",
	}}
	chain := config.Chain{Key: "evm:1", Pools: []config.PoolConfig{{
		ID: id, Protocol: "uniswap-v3", V3: &config.V3PoolConfig{
			ExpectedFactory: "0x" + strings.Repeat("ab", 20), ExpectedCodeSHA256: strings.Repeat("12", 32),
		},
	}}}
	position := func(topic, data string) Log {
		return Log{Address: id, Topics: []string{topic, party, "0x" + abiInt(-60), "0x" + abiInt(60)}, Data: "0x" + data}
	}
	swap := func(amount0, amount1, liquidity int64) Log {
		return Log{Address: id, Topics: []string{v3SwapTopic, party, party},
			Data: "0x" + abiInt(amount0) + abiInt(amount1) + fmt.Sprintf("%064x", after) + abiInt(liquidity) + abiInt(0)}
	}
	valid := []Log{
		{Address: id, Topics: []string{v3InitializeTopic}, Data: "0x" + fmt.Sprintf("%064x", start) + abiInt(0)},
		position(v3MintTopic, party[2:]+abiInt(100)+abiInt(2)+abiInt(2)),
		swap(-1, 2, 100),
		position(v3BurnTopic, abiInt(20)+abiInt(1)+abiInt(1)),
		swap(0, 1, 80),
	}
	verify := func(logs []Log) (error, error) {
		receipts := []Receipt{{Logs: logs[:3]}, {Logs: logs[3:]}}
		return verifyV3PriceEvents(t.Context(), qualifiedLogStream(receipts), []domain.Pool{pool}),
			verifyReceiptPoolTransitions(t.Context(), chain, receipts)
	}
	if live, archived := verify(valid); live != nil || archived != nil {
		t.Fatal(live, archived)
	}
	withOutputAtSamePrice := slices.Clone(valid)
	withOutputAtSamePrice[4] = swap(-1, 2, 80)
	if live, archived := verify(withOutputAtSamePrice); live == nil || live.Error() != "V3_SWAP_EVENT_OUTPUT_WITHOUT_PRICE_CHANGE" ||
		archived == nil || archived.Error() != "V3_SWAP_EVENT_OUTPUT_WITHOUT_PRICE_CHANGE" {
		t.Fatalf("output without price movement: live %v, archive %v", live, archived)
	}
	for _, test := range []struct {
		name string
		log  Log
		want string
	}{
		{"wrong direction before valid tail", swap(2, -1, 100), "V3_SWAP_EVENT_PRICE_DIRECTION"},
		{"impossible active liquidity before valid tail", swap(-1, 2, 101), "V3_SWAP_EVENT_ACTIVE_LIQUIDITY"},
	} {
		t.Run(test.name, func(t *testing.T) {
			logs := slices.Clone(valid)
			logs[2] = test.log
			live, archived := verify(logs)
			if live == nil || live.Error() != test.want || archived == nil || archived.Error() != test.want {
				t.Fatalf("live %v, archive %v, want %s", live, archived, test.want)
			}
		})
	}
}

func TestV3ReceiptReplayAllowsZeroAmountCrossingAtPriceBoundary(t *testing.T) {
	id := "0x" + strings.Repeat("34", 20)
	party := "0x" + strings.Repeat("0", 64)
	price, _ := domain.SqrtRatioAtTick(60)
	priceWord := fmt.Sprintf("%064x", price)
	receipts := []Receipt{{Logs: []Log{
		{Address: id, Topics: []string{v3InitializeTopic}, Data: "0x" + priceWord + abiInt(60)},
		{Address: id, Topics: []string{v3MintTopic, party, "0x" + abiInt(0), "0x" + abiInt(60)},
			Data: party + abiInt(15) + abiInt(0) + abiInt(1)},
		{Address: id, Topics: []string{v3SwapTopic, party, party},
			Data: "0x" + abiInt(0) + abiInt(0) + priceWord + abiInt(15) + abiInt(59)},
	}}}
	pool := domain.Pool{PoolID: id, Protocol: "uniswap-v3", V3: &domain.V3State{
		SqrtPriceX96: domain.Amount(price.String()), Tick: 59, TickSpacing: 60, Liquidity: "15",
	}}
	if err := verifyV3PriceEvents(t.Context(), qualifiedLogStream(receipts), []domain.Pool{pool}); err != nil {
		t.Fatal(err)
	}
}

func TestV3TickBatchPreservesCallerAnchorOrderAndTail(t *testing.T) {
	const pool = "pool-address"
	const origin = "caller-address"
	hash := "0x" + strings.Repeat("1", 64)
	for _, invalid := range []bool{false, true} {
		t.Run(fmt.Sprintf("bad-width-%t", invalid), func(t *testing.T) {
			type request struct {
				ID     int
				Method string
				Params []json.RawMessage
			}
			seen := make(chan int, 2)
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				var raw json.RawMessage
				if err := json.NewDecoder(r.Body).Decode(&raw); err != nil {
					t.Error(err)
					return
				}
				var calls []request
				grouped := raw[0] == '['
				if grouped {
					if err := json.Unmarshal(raw, &calls); err != nil {
						t.Error(err)
						return
					}
				} else {
					calls = make([]request, 1)
					if err := json.Unmarshal(raw, &calls[0]); err != nil {
						t.Error(err)
						return
					}
				}
				seen <- len(calls)
				replies := make([]map[string]any, len(calls))
				for i, call := range calls {
					index := i - 8
					if !grouped {
						index = 8
					}
					var args map[string]string
					var anchor map[string]any
					if call.ID != i+1 || call.Method != "eth_call" || len(call.Params) != 2 ||
						json.Unmarshal(call.Params[0], &args) != nil || json.Unmarshal(call.Params[1], &anchor) != nil ||
						args["from"] != origin || args["to"] != pool || args["data"] != "0xf30dba93"+signedArg(int32(index)) ||
						anchor["blockHash"] != hash || anchor["requireCanonical"] != true {
						t.Errorf("wrong tick request at index %d", index)
						return
					}
					value := "0x" + abiInt(int64(index+9)) + strings.Repeat("0", 6*64) + abiInt(1)
					if invalid && index == -2 {
						value = value[:len(value)-2]
					}
					replies[i] = map[string]any{"jsonrpc": "2.0", "id": call.ID, "result": value}
				}
				if grouped {
					slices.Reverse(replies)
					json.NewEncoder(w).Encode(replies)
				} else {
					json.NewEncoder(w).Encode(replies[0])
				}
			}))
			defer server.Close()
			reader := v3PoolReader{client: rpc.New([]string{server.URL}, 3*time.Second, 1<<16), address: pool,
				origin: origin, anchor: map[string]any{"blockHash": hash, "requireCanonical": true}}
			indices := make([]int32, 17)
			for i := range indices {
				indices[i] = int32(i - 8)
			}
			ticks, err := readV3Ticks(context.Background(), indices, 2, 16, false, nil, nil, reader.readTicks)
			if invalid {
				if err == nil || err.Error() != "V3_ABI_SIZE" || ticks != nil {
					t.Fatal(ticks, err)
				}
				return
			}
			if err != nil || len(ticks) != len(indices) || len(seen) != 2 || <-seen+<-seen != 17 {
				t.Fatal(ticks, err)
			}
			for i, tick := range ticks {
				if tick.Tick != indices[i] || string(tick.LiquidityGross) != fmt.Sprint(i+1) {
					t.Fatal(i, tick)
				}
			}
		})
	}
}
func TestV3HashPinnedReadChecksCodeBitmapAndEveryTick(t *testing.T) {
	for _, mode := range []string{"ok", "code", "missing-tick", "bad-net", "locked", "anchor", "word-budget", "minimum-price", "pancake-ok", "pancake-lm", "pancake-bad-protocol-fee", "uniswap-wide-protocol-fee", "slipstream-ok", "slipstream-module", "slipstream-unstaked-module", "slipstream-clone-unpinned", "factory-code-ok", "factory-code-mismatch", "swap-fees", "swap-fees-wide", "swap-oracle", "swap-oracle-uninitialized", "ordinary-uninitialized", "catalog-uninitialized", "catalog-uninitialized-reorg", "catalog-invalid-zero", "catalog-wrong-spacing"} {
		t.Run(mode, func(t *testing.T) {
			captureSwapFees := strings.HasPrefix(mode, "swap-fees")
			captureOracle := strings.HasPrefix(mode, "swap-oracle")
			catalogCandidate := strings.HasPrefix(mode, "catalog-")
			pending := catalogCandidate || mode == "ordinary-uninitialized"
			fixture := "../../../test/contracts/v3-state.json"
			if mode == "minimum-price" {
				fixture = "../../../test/contracts/v3-minimum-state.json"
			}
			raw, e := os.ReadFile(fixture)
			if e != nil {
				t.Fatal(e)
			}
			var pool domain.Pool
			if e = json.Unmarshal(raw, &pool); e != nil {
				t.Fatal(e)
			}
			if strings.HasPrefix(mode, "slipstream-") {
				pool.Protocol = "aerodrome-slipstream"
			}
			if strings.HasPrefix(mode, "pancake-") {
				pool.Protocol = "pancake-v3"
			}
			code := []byte{0x60, 1, 0x60, 0, 0x55}
			if mode == "slipstream-clone-unpinned" {
				code, _ = hex.DecodeString("363d3d373d3d3d363d73" + strings.Repeat("6", 40) + "5af43d82803e903d91602b57fd5bf3")
			}
			digest := sha256.Sum256(code)
			cfg := config.PoolConfig{ID: pool.PoolID, Protocol: pool.Protocol, Token0: pool.Token0, Token1: pool.Token1, FeeNumerator: pool.FeeNumerator, FeeDenominator: 1000000, V3: &config.V3PoolConfig{ExpectedFactory: pool.V3.Factory, ExpectedCodeSHA256: hex.EncodeToString(digest[:]), TickWordRadius: 1, MaxInitializedTicks: 32, MaxSteps: 512}}
			if strings.HasPrefix(mode, "slipstream-") {
				cfg.V3.ExpectedFactoryCodeSHA256 = cfg.V3.ExpectedCodeSHA256
			}
			if strings.HasPrefix(mode, "factory-code-") {
				cfg.V3.ExpectedFactoryCodeSHA256 = cfg.V3.ExpectedCodeSHA256
				if mode == "factory-code-mismatch" {
					cfg.V3.ExpectedFactoryCodeSHA256 = strings.Repeat("b", 64)
				}
			}
			if mode == "word-budget" {
				cfg.V3.MaxInitializedTicks = 1
			}
			var pinned atomic.Int32
			headers := 0
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				var q struct {
					Method string            `json:"method"`
					Params []json.RawMessage `json:"params"`
				}
				if json.NewDecoder(r.Body).Decode(&q) != nil {
					t.Error("request")
					return
				}
				var out any
				switch q.Method {
				case "eth_getBlockByNumber":
					headers++
					hash := "0x" + strings.Repeat("1", 64)
					if (mode == "anchor" || mode == "catalog-uninitialized-reorg") && headers > 1 {
						hash = "0x" + strings.Repeat("2", 64)
					}
					out = map[string]any{"number": "0x64", "hash": hash, "parentHash": "0x" + strings.Repeat("0", 64), "timestamp": "0x64", "transactions": []string{}, "receiptsRoot": "0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421"}
				case "eth_getCode", "eth_call":
					var anchor map[string]any
					json.Unmarshal(q.Params[1], &anchor)
					if anchor["blockHash"] != "0x"+strings.Repeat("1", 64) || anchor["requireCanonical"] != true {
						t.Error("unpinned V3 dependency")
					}
					pinned.Add(1)
					if q.Method == "eth_getCode" {
						out = "0x" + hex.EncodeToString(code)
						if mode == "code" {
							out = "0x00"
						}
						break
					}
					var call map[string]string
					json.Unmarshal(q.Params[0], &call)
					selector := call["data"][:10]
					switch selector {
					case "0x0dfe1681":
						out = "0x" + strings.Repeat("0", 24) + pool.Token0[2:]
					case "0xd21220a7":
						out = "0x" + strings.Repeat("0", 24) + pool.Token1[2:]
					case "0xc45a0155":
						out = "0x" + strings.Repeat("0", 24) + pool.V3.Factory[2:]
					case selectorUnstakedFeeModule:
						out = "0x" + abiInt(0)
						if mode == "slipstream-unstaked-module" {
							out = "0x" + abiInt(1)
						}
					case selectorSwapFeeModule:
						out = "0x" + abiInt(0)
						if mode == "slipstream-module" {
							out = "0x" + abiInt(1)
						}
					case "0x540d4918":
						out = "0x" + abiInt(0)
						if mode == "pancake-lm" {
							out = "0x" + abiInt(1)
						}
					case "0xddca3f43":
						out = "0x" + abiInt(int64(pool.FeeNumerator))
					case "0xd0c93a7c":
						out = "0x" + abiInt(int64(pool.V3.TickSpacing))
					case "0x1a686502":
						out = "0x" + fmt.Sprintf("%064x", pool.V3.Liquidity.Big())
						if pending {
							out = "0x" + abiInt(0)
						}
					case singletonSelector("feeGrowthGlobal0X128()"):
						out = "0x" + abiInt(101)
					case singletonSelector("feeGrowthGlobal1X128()"):
						out = "0x" + abiInt(102)
					case singletonSelector("protocolFees()"):
						out = "0x" + abiInt(21) + abiInt(22)
						if mode == "swap-fees-wide" {
							out = "0x" + fmt.Sprintf("%064x", new(big.Int).Lsh(big.NewInt(1), 128)) + abiInt(22)
						}
					case singletonSelector("observations(uint256)"):
						if !captureOracle || call["data"][10:] != abiInt(2) {
							t.Error("requested unexpected V3 observation")
						}
						initialized := int64(1)
						if mode == "swap-oracle-uninitialized" {
							initialized = 0
						}
						out = "0x" + abiInt(71) + abiInt(-110) + abiInt(45) + abiInt(initialized)
					case "0x3850c7bd":
						unlocked := int64(1)
						if mode == "locked" {
							unlocked = 0
						}
						feeProtocol := int64(0)
						if strings.HasPrefix(mode, "pancake-") || mode == "uniswap-wide-protocol-fee" {
							feeProtocol = 209718400
						}
						if mode == "pancake-bad-protocol-fee" {
							feeProtocol = 65535
						}
						out = "0x" + fmt.Sprintf("%064x", pool.V3.SqrtPriceX96.Big()) + abiInt(int64(pool.V3.Tick)) + abiInt(0) + abiInt(1) + abiInt(1) + abiInt(feeProtocol) + abiInt(unlocked)
						if captureOracle {
							out = "0x" + fmt.Sprintf("%064x", pool.V3.SqrtPriceX96.Big()) + abiInt(int64(pool.V3.Tick)) + abiInt(2) + abiInt(3) + abiInt(10) + abiInt(feeProtocol) + abiInt(unlocked)
						}
						if strings.HasPrefix(mode, "slipstream-") {
							out = "0x" + fmt.Sprintf("%064x", pool.V3.SqrtPriceX96.Big()) + abiInt(int64(pool.V3.Tick)) + abiInt(0) + abiInt(1) + abiInt(1) + abiInt(unlocked)
						}
						if pending {
							out = "0x" + strings.Repeat("0", 7*64)
							if mode == "catalog-invalid-zero" {
								out = "0x" + strings.Repeat("0", 6*64) + abiInt(1)
							}
						}
					case "0x5339c296":
						arg, _ := new(big.Int).SetString(call["data"][10:], 16)
						if arg.Bit(255) != 0 {
							arg.Sub(arg, new(big.Int).Lsh(big.NewInt(1), 256))
						}
						value := big.NewInt(0)
						for _, word := range pool.V3.TickWords {
							if int64(word.WordPos) == arg.Int64() {
								value = word.Bitmap.Big()
							}
						}
						out = "0x" + fmt.Sprintf("%064x", value)
					case "0xf30dba93":
						arg, _ := new(big.Int).SetString(call["data"][10:], 16)
						if arg.Bit(255) != 0 {
							arg.Sub(arg, new(big.Int).Lsh(big.NewInt(1), 256))
						}
						found := false
						for _, tick := range pool.V3.Ticks {
							if int64(tick.Tick) == arg.Int64() {
								net, _ := domain.ParseLiquidityNet(tick.LiquidityNet)
								if mode == "bad-net" {
									net.SetString("99999999999999999999999999999999999999", 10)
								}
								if net.Sign() < 0 {
									net.Add(net, new(big.Int).Lsh(big.NewInt(1), 256))
								}
								initialized := int64(1)
								if mode == "missing-tick" {
									initialized = 0
								}
								out = "0x" + fmt.Sprintf("%064x%064x", tick.LiquidityGross.Big(), net) + strings.Repeat("0", 64*5) + abiInt(initialized)
								if captureSwapFees {
									out = "0x" + fmt.Sprintf("%064x%064x", tick.LiquidityGross.Big(), net) + abiInt(int64(tick.Tick)+900000) + abiInt(int64(tick.Tick)+1000000) + strings.Repeat("0", 64*3) + abiInt(initialized)
								}
								if captureOracle {
									out = "0x" + fmt.Sprintf("%064x%064x", tick.LiquidityGross.Big(), net) + strings.Repeat("0", 64*2) + abiInt(int64(tick.Tick)) + abiInt(255) + abiInt(83) + abiInt(initialized)
								}
								if strings.HasPrefix(mode, "slipstream-") {
									out = "0x" + fmt.Sprintf("%064x%064x", tick.LiquidityGross.Big(), net) + strings.Repeat("0", 64*7) + abiInt(initialized)
								}
								found = true
							}
						}
						if !found {
							t.Error("unproven tick requested")
							out = "0x"
						}
					default:
						t.Error("unexpected selector", selector)
						out = "0x"
					}
				default:
					t.Error("unexpected RPC", q.Method)
				}
				json.NewEncoder(w).Encode(map[string]any{"jsonrpc": "2.0", "id": 1, "result": out})
			}))
			defer server.Close()
			a := Adapter{Client: rpc.New([]string{server.URL}, time.Second, 1<<20), Chain: config.Chain{Key: pool.ChainKey, Pools: []config.PoolConfig{cfg}, UniswapV3SwapFees: captureSwapFees, UniswapV3SwapOracle: captureOracle}}
			if catalogCandidate {
				spacing := pool.V3.TickSpacing
				if mode == "catalog-wrong-spacing" {
					spacing++
				}
				ref, found, err := a.ReadCatalogCandidateState(context.Background(), "0x64", spacing)
				if err == nil || len(found) != 0 || ref.Number != 100 || errors.Is(err, ErrV3PoolUninitialized) != (mode == "catalog-uninitialized") {
					t.Fatalf("incorrect candidate qualification: %+v %+v %v", ref, found, err)
				}
				return
			}
			_, pools, e := a.ReadState(context.Background(), "latest", true)
			if errors.Is(e, ErrV3PoolUninitialized) {
				t.Fatal("normal state read accepted a catalog-only result")
			}
			if mode != "ok" && mode != "minimum-price" && mode != "pancake-ok" && mode != "slipstream-ok" && mode != "factory-code-ok" && mode != "swap-fees" && mode != "swap-oracle" {
				if e == nil {
					t.Fatal("bad V3 state accepted", mode)
				}
				return
			}
			if e != nil || len(pools) != 1 || pools[0].V3 == nil {
				t.Fatal(pools, e)
			}
			if mode == "pancake-ok" && (pools[0].Protocol != "pancake-v3" || pools[0].V3.FeeProtocol != 209718400) {
				t.Fatal("wrong version/layout")
			}
			if fees := pools[0].V3.SwapFees; mode == "swap-fees" {
				if fees == nil || fees.FeeGrowthGlobal0X128 != "101" || fees.FeeGrowthGlobal1X128 != "102" || fees.ProtocolFees0 != "21" || fees.ProtocolFees1 != "22" || len(fees.Ticks) != len(pool.V3.Ticks) {
					t.Fatalf("incomplete swap fees %+v", fees)
				}
				for i, row := range fees.Ticks {
					if row.Tick != pools[0].V3.Ticks[i].Tick || row.FeeGrowthOutside0X128 != domain.Amount(fmt.Sprint(int64(row.Tick)+900000)) || row.FeeGrowthOutside1X128 != domain.Amount(fmt.Sprint(int64(row.Tick)+1000000)) {
						t.Fatalf("wrong tick fee growth %+v", row)
					}
				}
			} else if fees != nil {
				t.Fatal("swap fees captured without opt-in")
			}
			if oracle := pools[0].V3.Oracle; mode == "swap-oracle" {
				if oracle == nil || oracle.BankUnixTimestamp != 100 || oracle.ObservationIndex != 2 || oracle.ObservationCardinality != 3 || oracle.ObservationCardinalityNext != 10 || len(oracle.Ticks) != len(pool.V3.Ticks) {
					t.Fatalf("incomplete oracle %+v", oracle)
				}
				if oracle.LatestObservation != (domain.V3OracleObservation{BlockTimestamp: 71, TickCumulative: "-110", SecondsPerLiquidityCumulativeX128: "45"}) {
					t.Fatalf("wrong latest observation %+v", oracle.LatestObservation)
				}
				for i, row := range oracle.Ticks {
					if row.Tick != pools[0].V3.Ticks[i].Tick || row.TickCumulativeOutside != fmt.Sprint(row.Tick) || row.SecondsPerLiquidityOutsideX128 != "255" || row.SecondsOutside != 83 {
						t.Fatalf("wrong tick oracle %+v", row)
					}
				}
			} else if oracle != nil {
				t.Fatal("oracle captured without opt-in")
			}
			wantWords := 3
			if mode == "minimum-price" {
				wantWords = 2
			}
			if int(pinned.Load()) < 8+wantWords+len(pool.V3.Ticks) || len(pools[0].V3.TickWords) != wantWords || len(pools[0].V3.Ticks) != len(pool.V3.Ticks) || pools[0].V3.Ticks[len(pool.V3.Ticks)-1].LiquidityNet != pool.V3.Ticks[len(pool.V3.Ticks)-1].LiquidityNet {
				t.Fatal("dependencies incomplete", pinned.Load())
			}
		})
	}
}

func TestV3TickReadsBoundConcurrencyKeepOrderAndRejectPartialState(t *testing.T) {
	for _, fail := range []bool{false, true} {
		t.Run(fmt.Sprintf("failure-%t", fail), func(t *testing.T) {
			ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
			defer cancel()
			indices := []int32{-5, -4, -3, -2, -1, 0, 1, 2, 3}
			// Keep the first response pending until the next three have started.
			started := make(chan string, len(indices))
			release := make(chan struct{})
			var active atomic.Int32
			call := func(ctx context.Context, data string, words int) ([]byte, error) {
				n := active.Add(1)
				defer active.Add(-1)
				if n > 4 || words != 8 {
					t.Errorf("in flight %d, words %d", n, words)
				}
				started <- data
				select {
				case <-release:
				case <-ctx.Done():
					return nil, ctx.Err()
				}
				value := make([]byte, words*32)
				value[31], value[len(value)-1] = 1, 1
				if fail && data == "0xf30dba93"+signedArg(-3) {
					value[len(value)-1] = 0
				}
				return value, nil
			}
			type result struct {
				ticks []domain.V3Tick
				err   error
			}
			done := make(chan result, 1)
			go func() {
				ticks, err := readV3Ticks(ctx, indices, 4, 0, false, nil, nil, func(ctx context.Context, batch []int32, words int) ([][]byte, error) {
					raw, err := call(ctx, "0xf30dba93"+signedArg(batch[0]), words)
					return [][]byte{raw}, err
				})
				done <- result{ticks, err}
			}()
			for range 4 {
				select {
				case <-started:
				case <-ctx.Done():
					t.Fatal("four bounded reads did not start")
				}
			}
			close(release)
			got := <-done
			if active.Load() != 0 {
				t.Fatal("tick requests remained in flight")
			}
			if fail {
				if got.err == nil || got.err.Error() != "V3_INCOMPLETE_TICKS" || got.ticks != nil {
					t.Fatalf("published partial ticks %v, error %v", got.ticks, got.err)
				}
				return
			}
			if got.err != nil || len(got.ticks) != len(indices) {
				t.Fatal(got.err, len(got.ticks))
			}
			for i, tick := range got.ticks {
				if tick.Tick != indices[i] {
					t.Fatal("bitmap order changed", got.ticks)
				}
			}
		})
	}
}
