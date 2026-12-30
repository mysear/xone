package evm

import (
	"context"
	"encoding/hex"
	"errors"
	"fmt"
	"math/big"
	"math/rand"
	"reflect"
	"strconv"
	"strings"
	"testing"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

const pairEventSeed int64 = 0x50414952

var (
	pairEventBlock  = domain.BlockRef{ChainKey: "evm:1", Number: 123456, Hash: "0x" + strings.Repeat("ab", 32), ParentHash: "0x" + strings.Repeat("cd", 32), TimestampMS: 1700000000000}
	pairEventToken0 = "0x1234567890abcdef1234567890abcdef12341001"
	pairEventToken1 = "0x0234567890abcdef1234567890abcdef12345002"
)

func pairEventRandomAddress(r *rand.Rand) string {
	b := make([]byte, 20)
	_, _ = r.Read(b)
	if new(big.Int).SetBytes(b).Sign() == 0 {
		b[19] = 1
	}
	return "0x" + hex.EncodeToString(b)
}

func pairEventRandomHash(r *rand.Rand) string {
	b := make([]byte, 32)
	_, _ = r.Read(b)
	return "0x" + hex.EncodeToString(b)
}

func pairEventFirstFact[T any](topics []string, facts []T) (T, error) {
	if len(facts) > 0 {
		return facts[0], nil
	}
	var zero T
	if len(topics) == 0 {
		return zero, errors.New("SKIPPED")
	}
	panic("known event silently skipped")
}

func pairEventWordAt(data string, word int, high bool, value *big.Int) string {
	raw, _ := hex.DecodeString(strings.TrimPrefix(data, "0x"))
	part := eventWord(value)
	start := word * 32
	if high {
		copy(raw[start:start+16], part[16:])
	} else {
		copy(raw[start+16:start+32], part[16:])
	}
	return eventHex(raw)
}

func pairEventPacked(high, low *big.Int) []byte {
	return eventWord(new(big.Int).Or(new(big.Int).Lsh(new(big.Int).Set(high), 128), low))
}

func pairEventTopicAddress(address string) string {
	return "0x" + strings.Repeat("0", 24) + strings.TrimPrefix(address, "0x")
}

func pairEventAmountDecoder(topic string) func(Log) (any, error) {
	return func(l Log) (any, error) {
		raw, err := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
		if err != nil {
			return [4]domain.Amount{}, err
		}
		return decodeSwapAmounts(raw, topic)
	}
}

func pairEventSwapAmountSpec(name, topic string) eventSpec {
	return eventSpec{
		name: name, topics: 1, words: 4,
		fields: []eventField{{"amount0-in", -1, 0, 256, false}, {"amount1-in", -1, 1, 256, false}, {"amount0-out", -1, 2, 256, false}, {"amount1-out", -1, 3, 256, false}},
		build: func(r *rand.Rand, i int) (Log, any) {
			values := [4]*big.Int{}
			for j := range values {
				values[j] = eventValue(r, 256, false)
			}
			want := [4]domain.Amount{}
			words := make([][]byte, len(values))
			for j, value := range values {
				want[j] = domain.Amount(value.String())
				words[j] = eventWord(value)
			}
			return Log{Topics: []string{topic}, Data: eventHex(words...)}, want
		},
		decode: pairEventAmountDecoder(topic),
		tolerated: map[string]string{
			"topics-empty": "decodeSwapAmounts has no topic input, facts.go:597",
			"topics-short": "decodeSwapAmounts has no topic input, facts.go:597",
			"topics-long":  "decodeSwapAmounts has no topic input, facts.go:597",
		},
	}
}

func pairEventSwapContextSpec(name, topic string, block domain.BlockRef, pool config.PoolConfig, version string) eventSpec {
	return eventSpec{
		name: name, topics: 3, words: 4,
		fields: []eventField{{"sender", 1, 0, 160, false}, {"recipient", 2, 0, 160, false}, {"amount0-in", -1, 0, 256, false}, {"amount1-in", -1, 1, 256, false}, {"amount0-out", -1, 2, 256, false}, {"amount1-out", -1, 3, 256, false}},
		build: func(r *rand.Rand, i int) (Log, any) {
			values := [4]*big.Int{}
			words := make([][]byte, len(values))
			wantAmounts := [4]domain.Amount{}
			for j := range values {
				values[j] = eventValue(r, 256, false)
				words[j] = eventWord(values[j])
				wantAmounts[j] = domain.Amount(values[j].String())
			}
			sender := pairEventRandomAddress(r)
			recipient := pairEventRandomAddress(r)
			txIndex, logIndex := uint64(300+i), uint64(70000+i)
			log := Log{Address: pool.ID, TxHash: pairEventRandomHash(r), TxIndex: fmt.Sprintf("0x%x", txIndex), Index: fmt.Sprintf("0x%x", logIndex), Topics: []string{topic, pairEventTopicAddress(sender), pairEventTopicAddress(recipient)}, Data: eventHex(words...)}
			want := domain.SwapFact{EventID: fmt.Sprintf("%s/%s/%d/%d", block.ChainKey, block.Hash, txIndex, logIndex), TxHash: log.TxHash, TxIndex: txIndex, LogIndex: logIndex, PoolID: pool.ID, Token0: pool.Token0, Token1: pool.Token1, Amount0In: wantAmounts[0], Amount1In: wantAmounts[1], Amount0Out: wantAmounts[2], Amount1Out: wantAmounts[3]}
			return log, want
		},
		decode: func(l Log) (any, error) {
			facts, err := decodeSwapFactsContext(context.Background(), block, []Receipt{{Logs: []Log{l}}}, []config.PoolConfig{pool}, version, false)
			if err != nil {
				return nil, err
			}
			return pairEventFirstFact(l.Topics, facts)
		},
	}
}

func pairEventLFJPool() config.PoolConfig {
	return config.PoolConfig{ID: "0x3456789012345678901234567890123456782101", Protocol: domain.LfjProtocol, Token0: pairEventToken0, Token1: pairEventToken1, Lfj: &config.LfjConfig{
		ExpectedCodeSHA256: strings.Repeat("11", 32), ExpectedFactory: "0x0000000000000000000000000000000000002102", ExpectedFactoryCodeSHA256: strings.Repeat("22", 32), ExpectedImplementation: "0x0000000000000000000000000000000000002103", ExpectedImplementationCodeSHA256: strings.Repeat("33", 32),
	}}
}

func pairEventLFJPayload(r *rand.Rand, i int) ([][]byte, [4]domain.Amount, uint32) {
	max := new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 128), big.NewInt(1))
	values := []*big.Int{big.NewInt(1), big.NewInt(2), new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 64), big.NewInt(1)), new(big.Int).Lsh(big.NewInt(1), 64), new(big.Int).Sub(max, big.NewInt(3)), new(big.Int).Set(max)}
	gross := new(big.Int).Set(values[i%len(values)])
	if i%8 >= 6 {
		gross = eventValue(r, 128, false)
		if gross.Sign() == 0 {
			gross.SetInt64(1)
		}
	}
	protocol := big.NewInt(0)
	if i%3 != 1 {
		protocol.SetUint64(uint64((i % 4) + 1))
	}
	if gross.Cmp(protocol) <= 0 {
		gross.Set(new(big.Int).Add(protocol, big.NewInt(1)))
	}
	input := new(big.Int).Sub(gross, protocol)
	output := new(big.Int).Set(values[(i+2)%len(values)])
	if i%8 >= 6 {
		output = eventValue(r, 128, false)
		if output.Sign() == 0 {
			output.SetInt64(1)
		}
	}
	input0, input1, output0, output1 := new(big.Int), new(big.Int), new(big.Int), new(big.Int)
	if i%2 == 0 {
		input0.Set(input)
		output1.Set(output)
	} else {
		input1.Set(input)
		output0.Set(output)
	}
	total0, total1, protocol0, protocol1 := new(big.Int), new(big.Int), new(big.Int), new(big.Int)
	total := new(big.Int).Set(protocol)
	switch i % 3 {
	case 1:
		// Include the boundary where total fees consume the whole gross input.
		total.Set(gross)
	case 2:
		// Include a genuine LP fee in addition to the protocol fee.
		total.Add(protocol, big.NewInt(1))
		if total.Cmp(gross) > 0 {
			total.Set(gross)
		}
	}
	if i%2 == 0 {
		total0.Set(total)
		protocol0.Set(protocol)
	} else {
		total1.Set(total)
		protocol1.Set(protocol)
	}
	binValues := []uint32{0, 1, 1 << 23, 1<<24 - 1}
	bin := binValues[i%len(binValues)]
	state := new(big.Int).SetUint64(uint64(binValues[(i+1)%len(binValues)]))
	words := [][]byte{eventWord(new(big.Int).SetUint64(uint64(bin))), pairEventPacked(input1, input0), pairEventPacked(output1, output0), eventWord(state), pairEventPacked(total1, total0), pairEventPacked(protocol1, protocol0)}
	want := [4]domain.Amount{"0", "0", "0", "0"}
	if i%2 == 0 {
		want[0], want[3] = domain.Amount(gross.String()), domain.Amount(output.String())
	} else {
		want[1], want[2] = domain.Amount(gross.String()), domain.Amount(output.String())
	}
	_ = r
	return words, want, bin
}

func pairEventLFJContextSpec(version string) eventSpec {
	block := pairEventBlock
	block.ChainKey = "evm:43114"
	pool := pairEventLFJPool()
	return eventSpec{
		name: "pairEvent-decodeSwapFactsContext-lfj-" + version, topics: 3, words: 6,
		fields: []eventField{{"sender", 1, 0, 160, false}, {"recipient", 2, 0, 160, false}, {"bin-id", -1, 0, 24, false}, {"amounts-in-packed", -1, 1, 256, false}, {"amounts-out-packed", -1, 2, 256, false}, {"bin-state", -1, 3, 24, false}, {"total-fees-packed", -1, 4, 256, false}, {"protocol-fees-packed", -1, 5, 256, false}},
		build: func(r *rand.Rand, i int) (Log, any) {
			words, amounts, bin := pairEventLFJPayload(r, i)
			sender := pairEventRandomAddress(r)
			recipient := pairEventRandomAddress(r)
			txIndex, logIndex := uint64(300+i), uint64(70000+i)
			log := Log{Address: pool.ID, TxHash: pairEventRandomHash(r), TxIndex: fmt.Sprintf("0x%x", txIndex), Index: fmt.Sprintf("0x%x", logIndex), Topics: []string{lfjV21SwapTopic, pairEventTopicAddress(sender), pairEventTopicAddress(recipient)}, Data: eventHex(words...)}
			want := domain.SwapFact{LFJBinID: &bin, EventID: fmt.Sprintf("%s/%s/%d/%d", block.ChainKey, block.Hash, txIndex, logIndex), TxHash: log.TxHash, TxIndex: txIndex, LogIndex: logIndex, PoolID: pool.ID, Token0: pool.Token0, Token1: pool.Token1, Amount0In: amounts[0], Amount1In: amounts[1], Amount0Out: amounts[2], Amount1Out: amounts[3]}
			return log, want
		},
		decode: func(l Log) (any, error) {
			facts, err := decodeSwapFactsContext(context.Background(), block, []Receipt{{Logs: []Log{l}}}, []config.PoolConfig{pool}, version, false)
			if err != nil {
				return nil, err
			}
			return pairEventFirstFact(l.Topics, facts)
		},
	}
}

func pairEventLFJSpec() eventSpec {
	return eventSpec{
		name: "pairEvent-decodeLFJV21SwapAmounts", topics: 1, words: 6,
		fields: []eventField{
			{"bin-id", -1, 0, 24, false},
			{"amounts-in-packed", -1, 1, 256, false},
			{"amounts-out-packed", -1, 2, 256, false},
			{"bin-state", -1, 3, 24, false},
			{"total-fees-packed", -1, 4, 256, false},
			{"protocol-fees-packed", -1, 5, 256, false},
		},
		build: func(r *rand.Rand, i int) (Log, any) {
			words, want, _ := pairEventLFJPayload(r, i)
			return Log{Topics: []string{lfjV21SwapTopic}, Data: eventHex(words...)}, want
		},
		decode: func(l Log) (any, error) {
			raw, err := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
			if err != nil {
				return [4]domain.Amount{}, err
			}
			return decodeLFJV21SwapAmounts(raw)
		},
		tolerated: map[string]string{
			"topics-empty": "decodeLFJV21SwapAmounts has no topic input, facts.go:656",
			"topics-short": "decodeLFJV21SwapAmounts has no topic input, facts.go:656",
			"topics-long":  "decodeLFJV21SwapAmounts has no topic input, facts.go:656",
		},
		semantic: map[string]func(*rand.Rand, *Log){
			"both-inputs": func(_ *rand.Rand, l *Log) {
				raw, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
				if new(big.Int).SetBytes(raw[48:64]).Sign() > 0 {
					l.Data = pairEventWordAt(l.Data, 1, true, big.NewInt(1))
				} else {
					l.Data = pairEventWordAt(l.Data, 1, false, big.NewInt(1))
				}
			},
			"same-token-in-and-out": func(_ *rand.Rand, l *Log) {
				raw, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
				if new(big.Int).SetBytes(raw[48:64]).Sign() > 0 {
					l.Data = pairEventWordAt(l.Data, 2, false, big.NewInt(1))
				} else {
					l.Data = pairEventWordAt(l.Data, 2, true, big.NewInt(1))
				}
			},
			"protocol-fee-exceeds-total": func(_ *rand.Rand, l *Log) {
				raw, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
				if new(big.Int).SetBytes(raw[48:64]).Sign() > 0 {
					l.Data = pairEventWordAt(l.Data, 5, false, new(big.Int).Lsh(big.NewInt(1), 127))
				} else {
					l.Data = pairEventWordAt(l.Data, 5, true, new(big.Int).Lsh(big.NewInt(1), 127))
				}
			},
			"total-fee-exceeds-input": func(_ *rand.Rand, l *Log) {
				raw, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
				high := false
				input := new(big.Int)
				protocol := new(big.Int)
				if new(big.Int).SetBytes(raw[48:64]).Sign() > 0 {
					input.SetBytes(raw[48:64])
					protocol.SetBytes(raw[176:192])
					high = false
				} else {
					input.SetBytes(raw[32:48])
					protocol.SetBytes(raw[160:176])
					high = true
				}
				gross := new(big.Int).Add(input, protocol)
				max := new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 128), big.NewInt(1))
				if gross.Cmp(max) >= 0 {
					// 2^128 cannot be encoded in the fee half-word. Lower the
					// net input by one and keep totalFees at uint128 max.
					l.Data = pairEventWordAt(l.Data, 1, high, new(big.Int).Sub(input, big.NewInt(1)))
					l.Data = pairEventWordAt(l.Data, 4, high, max)
				} else {
					l.Data = pairEventWordAt(l.Data, 4, high, new(big.Int).Add(gross, big.NewInt(1)))
				}
			},
			"gross-input-overflow": func(_ *rand.Rand, l *Log) {
				raw, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
				max := new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 128), big.NewInt(1))
				if new(big.Int).SetBytes(raw[48:64]).Sign() > 0 {
					l.Data = pairEventWordAt(l.Data, 5, false, max)
				} else {
					l.Data = pairEventWordAt(l.Data, 5, true, max)
				}
			},
		},
	}
}

func pairEventSyncSpec(name string, width int, topic string) eventSpec {
	return eventSpec{
		name: name, topics: 1, words: 2,
		fields: []eventField{{"reserve0", -1, 0, width, false}, {"reserve1", -1, 1, width, false}},
		build: func(r *rand.Rand, i int) (Log, any) {
			a := eventValue(r, width, false)
			b := eventValue(r, width, false)
			want := pairReserves{new(big.Int).SetBytes(eventWord(a)), new(big.Int).SetBytes(eventWord(b))}
			return Log{Topics: []string{topic}, Data: eventHex(eventWord(a), eventWord(b))}, want
		},
		decode: func(l Log) (any, error) { return decodePairSync(l, width) },
	}
}

func pairEventPairPool(op bool) (domain.BlockRef, config.PoolConfig, string) {
	block := pairEventBlock
	pool := config.PoolConfig{ID: "0x4567890123456789012345678901234567892001", Protocol: "uniswap-v2", Token0: pairEventToken0, Token1: pairEventToken1}
	version := domain.LegacyV2SwapDecoder + domain.PairLiquidityDecoderSuffix
	if op {
		block.ChainKey = "evm:10"
		pool.ID = "0x4567890123456789012345678901234567892002"
		pool.Protocol = "velodrome-v2-volatile"
		pool.Stable = &config.StablePoolConfig{ExpectedFactory: "0x0000000000000000000000000000000000002003", ExpectedCodeSHA256: strings.Repeat("12", 32)}
		version = domain.NativeOPStackSwapDecoder + domain.PairLiquidityDecoderSuffix
	}
	return block, pool, version
}

func pairEventLiquiditySpec(name string, op bool, kind string) eventSpec {
	block, pool, version := pairEventPairPool(op)
	topics := 2
	topic := pairMintTopic
	if kind == "BURN" {
		topics = 3
		topic = pairBurnTopic
		if op {
			topic = opPairBurnTopic
		}
	}
	return eventSpec{
		name: name, topics: topics, words: 2,
		fields: func() []eventField {
			out := []eventField{{"amount0", -1, 0, 256, false}, {"amount1", -1, 1, 256, false}}
			for i := 1; i < topics; i++ {
				out = append(out, eventField{fmt.Sprintf("address-%d", i), i, 0, 160, false})
			}
			return out
		}(),
		build: func(r *rand.Rand, i int) (Log, any) {
			a := eventValue(r, 256, false)
			b := eventValue(r, 256, false)
			sender := pairEventRandomAddress(r)
			recipient := pairEventRandomAddress(r)
			top := []string{topic, pairEventTopicAddress(sender)}
			if topics == 3 {
				top = append(top, pairEventTopicAddress(recipient))
			}
			txIndex, logIndex := uint64(300+i), uint64(70000+i)
			log := Log{Address: pool.ID, TxHash: pairEventRandomHash(r), TxIndex: fmt.Sprintf("0x%x", txIndex), Index: fmt.Sprintf("0x%x", logIndex), Topics: top, Data: eventHex(eventWord(a), eventWord(b))}
			want := domain.LiquidityFact{EventID: fmt.Sprintf("%s/%s/%d/%d", block.ChainKey, block.Hash, txIndex, logIndex), TxHash: strings.ToLower(log.TxHash), TxIndex: txIndex, LogIndex: logIndex, PoolID: pool.ID, Token0: pool.Token0, Token1: pool.Token1, Kind: kind, Amount0: domain.Amount(a.String()), Amount1: domain.Amount(b.String()), AmountUnit: domain.TokenAtomAmountUnit, Sender: sender}
			if kind == "MINT" {
				want.Recipient = ""
			} else {
				want.Recipient = recipient
			}
			return log, want
		},
		decode: func(l Log) (any, error) {
			receipts := []Receipt{{TxHash: l.TxHash, TxIndex: l.TxIndex, Logs: []Log{l}}}
			facts, err := decodePairLiquidity(context.Background(), block, receipts, []config.PoolConfig{pool}, version)
			if err != nil {
				return nil, err
			}
			return pairEventFirstFact(l.Topics, facts)
		},
	}
}

func pairEventTridentPool() config.PoolConfig {
	return config.PoolConfig{ID: "0x5678901234567890123456789012345678905001", Protocol: domain.TridentProtocol, Token0: pairEventToken0, Token1: pairEventToken1, TridentConstantProduct: &config.TridentConfig{}}
}

func pairEventTridentReceipt(log Log) Receipt {
	return Receipt{BlockHash: pairEventBlock.Hash, BlockNumber: fmt.Sprintf("0x%x", pairEventBlock.Number), TxHash: log.TxHash, TxIndex: log.TxIndex, Status: "0x1", Logs: []Log{log}}
}

func pairEventTridentSwapSpec() eventSpec {
	pool := pairEventTridentPool()
	return eventSpec{
		name: "pairEvent-decodeTridentSwapFact", topics: 4, words: 2,
		fields: []eventField{{"recipient", 1, 0, 160, false}, {"token-in", 2, 0, 160, false}, {"token-out", 3, 0, 160, false}, {"input-shares", -1, 0, 256, false}, {"output-shares", -1, 1, 256, false}},
		build: func(r *rand.Rand, i int) (Log, any) {
			recipient := pairEventRandomAddress(r)
			input := eventValue(r, 256, false)
			output := eventValue(r, 256, false)
			in, out := pool.Token0, pool.Token1
			if i%2 == 1 {
				in, out = out, in
			}
			txIndex, logIndex := uint64(300+i), uint64(70000+i)
			log := Log{BlockHash: pairEventBlock.Hash, BlockNumber: fmt.Sprintf("0x%x", pairEventBlock.Number), TxHash: pairEventRandomHash(r), TxIndex: fmt.Sprintf("0x%x", txIndex), Index: fmt.Sprintf("0x%x", logIndex), Address: pool.ID, Topics: []string{tridentSwapTopic, pairEventTopicAddress(recipient), pairEventTopicAddress(in), pairEventTopicAddress(out)}, Data: eventHex(eventWord(input), eventWord(output))}
			want := TridentSwapFact{EventID: fmt.Sprintf("%s/%s/%d/%d", pairEventBlock.ChainKey, pairEventBlock.Hash, txIndex, logIndex), TxHash: log.TxHash, TxIndex: txIndex, LogIndex: logIndex, PoolID: pool.ID, Recipient: recipient, TokenIn: in, TokenOut: out, InputShares: domain.Amount(input.String()), OutputShares: domain.Amount(output.String())}
			return log, want
		},
		decode: func(l Log) (any, error) {
			return decodeTridentSwapFact(pairEventBlock, pairEventTridentReceipt(l), l, pool)
		},
	}
}

func pairEventTridentSwapFactsSpec() eventSpec {
	s := pairEventTridentSwapSpec()
	s.name = "pairEvent-DecodeTridentSwapFacts"
	s.decode = func(l Log) (any, error) {
		pool := pairEventTridentPool()
		facts, err := DecodeTridentSwapFacts(context.Background(), pairEventBlock, []Receipt{pairEventTridentReceipt(l)}, []config.PoolConfig{pool})
		if err != nil {
			return nil, err
		}
		return pairEventFirstFact(l.Topics, facts)
	}
	return s
}

func pairEventTridentLiquiditySpec(name, kind string) eventSpec {
	pool := pairEventTridentPool()
	topics := 3
	topic := tridentMintTopic
	width := 256
	if kind == "BURN" {
		topic = tridentBurnTopic
	} else if kind == "SYNC" {
		topic = sync256Topic
		topics = 1
		width = 112
	}
	fields := []eventField{{"amount0", -1, 0, width, false}, {"amount1", -1, 1, width, false}}
	if topics == 3 {
		fields = append(fields, eventField{"sender", 1, 0, 160, false}, eventField{"recipient", 2, 0, 160, false})
	}
	return eventSpec{
		name: name, topics: topics, words: 2, fields: fields,
		build: func(r *rand.Rand, i int) (Log, any) {
			a, b := eventValue(r, width, false), eventValue(r, width, false)
			txIndex, logIndex := uint64(300+i), uint64(70000+i)
			log := Log{BlockHash: pairEventBlock.Hash, BlockNumber: fmt.Sprintf("0x%x", pairEventBlock.Number), TxHash: pairEventRandomHash(r), TxIndex: fmt.Sprintf("0x%x", txIndex), Index: fmt.Sprintf("0x%x", logIndex), Address: pool.ID, Data: eventHex(eventWord(a), eventWord(b))}
			log.Topics = []string{topic}
			if topics == 3 {
				log.Topics = append(log.Topics, pairEventTopicAddress(pairEventRandomAddress(r)), pairEventTopicAddress(pairEventRandomAddress(r)))
			}
			want := domain.LiquidityFact{EventID: fmt.Sprintf("%s/%s/%d/%d", pairEventBlock.ChainKey, pairEventBlock.Hash, txIndex, logIndex), TxHash: log.TxHash, TxIndex: txIndex, LogIndex: logIndex, PoolID: pool.ID, Token0: pool.Token0, Token1: pool.Token1, Kind: kind, Amount0: domain.Amount(a.String()), Amount1: domain.Amount(b.String()), AmountUnit: domain.BentoBoxShareAmountUnit}
			if topics == 3 {
				want.Sender = ""
				want.Recipient = ""
				if len(log.Topics) == 3 {
					want.Sender = "0x" + strings.ToLower(log.Topics[1][26:])
					want.Recipient = "0x" + strings.ToLower(log.Topics[2][26:])
				}
			}
			return log, want
		},
		decode: func(l Log) (any, error) {
			return decodeTridentLiquidityFact(pairEventBlock, pairEventTridentReceipt(l), l, pool, kind)
		},
	}
}

func pairEventTridentLiquidityFactsSpec(name, kind string) eventSpec {
	s := pairEventTridentLiquiditySpec(name, kind)
	s.decode = func(l Log) (any, error) {
		pool := pairEventTridentPool()
		facts, err := DecodeTridentLiquidityFacts(context.Background(), pairEventBlock, []Receipt{pairEventTridentReceipt(l)}, []config.PoolConfig{pool})
		if err != nil {
			return nil, err
		}
		return pairEventFirstFact(l.Topics, facts)
	}
	return s
}

func pairEventCompletePool() config.PoolConfig {
	return config.PoolConfig{
		ID:       "0x000000000000000000000000000000000000c001",
		Protocol: domain.V2CompleteProtocol,
		V2:       &config.V2PoolConfig{ExpectedCodeSHA256: domain.V2CompletePairCodeSHA256},
	}
}

func pairEventCompleteSync(pool string, a, b uint64) Log {
	return Log{Address: pool, Topics: []string{v2SyncTopic}, Data: eventHex(eventWord(new(big.Int).SetUint64(a)), eventWord(new(big.Int).SetUint64(b)))}
}

func pairEventCompleteSyncBig(pool string, a, b *big.Int) Log {
	return Log{Address: pool, Topics: []string{v2SyncTopic}, Data: eventHex(eventWord(a), eventWord(b))}
}

func pairEventCompleteTransfer(pool, from, to string, amount uint64) Log {
	topic := func(address string) string {
		if address == pairZeroTopic {
			return pairZeroTopic
		}
		return pairEventTopicAddress(address)
	}
	return Log{Address: pool, Topics: []string{pairLPTransferTopic, topic(from), topic(to)}, Data: eventHex(eventWord(new(big.Int).SetUint64(amount)))}
}

func pairEventCompleteTransferBig(pool, from, to string, amount *big.Int) Log {
	topic := func(address string) string {
		if address == pairZeroTopic {
			return pairZeroTopic
		}
		return pairEventTopicAddress(address)
	}
	return Log{Address: pool, Topics: []string{pairLPTransferTopic, topic(from), topic(to)}, Data: eventHex(eventWord(amount))}
}

func pairEventCompleteMint(pool string, a, b uint64) Log {
	return Log{Address: pool, Topics: []string{pairMintTopic, pairEventTopicAddress("0x000000000000000000000000000000000000c002")}, Data: eventHex(eventWord(new(big.Int).SetUint64(a)), eventWord(new(big.Int).SetUint64(b)))}
}

func pairEventCompleteMintBig(pool string, a, b *big.Int) Log {
	return Log{Address: pool, Topics: []string{pairMintTopic, pairEventTopicAddress("0x000000000000000000000000000000000000c002")}, Data: eventHex(eventWord(a), eventWord(b))}
}

func pairEventCompleteBurn(pool string, a, b uint64) Log {
	return Log{Address: pool, Topics: []string{pairBurnTopic, pairEventTopicAddress("0x000000000000000000000000000000000000c002"), pairEventTopicAddress("0x000000000000000000000000000000000000c003")}, Data: eventHex(eventWord(new(big.Int).SetUint64(a)), eventWord(new(big.Int).SetUint64(b)))}
}

func pairEventCompleteBurnBig(pool string, a, b *big.Int) Log {
	return Log{Address: pool, Topics: []string{pairBurnTopic, pairEventTopicAddress("0x000000000000000000000000000000000000c002"), pairEventTopicAddress("0x000000000000000000000000000000000000c003")}, Data: eventHex(eventWord(a), eventWord(b))}
}

func pairEventCompleteSwap(pool string, in0, in1, out0, out1 uint64) Log {
	return Log{Address: pool, Topics: []string{V2SwapTopic, pairEventTopicAddress("0x000000000000000000000000000000000000c002"), pairEventTopicAddress("0x000000000000000000000000000000000000c003")}, Data: eventHex(eventWord(new(big.Int).SetUint64(in0)), eventWord(new(big.Int).SetUint64(in1)), eventWord(new(big.Int).SetUint64(out0)), eventWord(new(big.Int).SetUint64(out1)))}
}

func pairEventCompleteSwapBig(pool string, in0, in1, out0, out1 *big.Int) Log {
	return Log{Address: pool, Topics: []string{V2SwapTopic, pairEventTopicAddress("0x000000000000000000000000000000000000c002"), pairEventTopicAddress("0x000000000000000000000000000000000000c003")}, Data: eventHex(eventWord(in0), eventWord(in1), eventWord(out0), eventWord(out1))}
}

func pairEventReplaceDataWord(log Log, index int, value *big.Int) Log {
	words, _ := hex.DecodeString(strings.TrimPrefix(log.Data, "0x"))
	copy(words[index*32:(index+1)*32], eventWord(value))
	log.Data = eventHex(words)
	return log
}

func pairEventCompleteReceipt(logs ...Log) []Receipt {
	return []Receipt{{Logs: logs}}
}

func TestPairEventCompleteV2ReceiptTransitionsCategories(t *testing.T) {
	p := pairEventCompletePool()
	validMint := pairEventCompleteReceipt(
		pairEventCompleteSync(p.ID, 100, 100),
		pairEventCompleteTransfer(p.ID, pairZeroTopic, "0x000000000000000000000000000000000000c002", 1),
		pairEventCompleteSync(p.ID, 110, 110),
		pairEventCompleteMint(p.ID, 10, 10),
	)
	validBurn := pairEventCompleteReceipt(
		pairEventCompleteSync(p.ID, 100, 100),
		pairEventCompleteTransfer(p.ID, p.ID, pairZeroTopic, 1),
		pairEventCompleteSync(p.ID, 90, 90),
		pairEventCompleteBurn(p.ID, 10, 10),
	)
	validSwap := pairEventCompleteReceipt(
		pairEventCompleteSync(p.ID, 100, 100),
		pairEventCompleteSync(p.ID, 110, 91),
		pairEventCompleteSwap(p.ID, 10, 0, 0, 9),
	)
	// Independently derive the swap boundary and constant-product check used by
	// the valid fixture. This keeps the expected transition separate from the
	// production validator under test.
	before0, before1 := big.NewInt(100), big.NewInt(100)
	after0, after1 := big.NewInt(110), big.NewInt(91)
	in0, in1, out0, out1 := big.NewInt(10), big.NewInt(0), big.NewInt(0), big.NewInt(9)
	if new(big.Int).Sub(after0, new(big.Int).Sub(before0, out0)).Cmp(in0) != 0 ||
		new(big.Int).Sub(after1, new(big.Int).Sub(before1, out1)).Cmp(in1) != 0 {
		t.Fatal("valid swap fixture has an incorrect reserve delta")
	}
	adjusted0 := new(big.Int).Sub(new(big.Int).Mul(after0, big.NewInt(1000)), new(big.Int).Mul(in0, big.NewInt(3)))
	adjusted1 := new(big.Int).Sub(new(big.Int).Mul(after1, big.NewInt(1000)), new(big.Int).Mul(in1, big.NewInt(3)))
	kBefore := new(big.Int).Mul(before0, before1)
	kBefore.Mul(kBefore, big.NewInt(1000*1000))
	kAfter := new(big.Int).Mul(adjusted0, adjusted1)
	if kAfter.Cmp(kBefore) < 0 {
		t.Fatal("valid swap fixture fails independently calculated K check")
	}
	noise := Log{Address: p.ID, Topics: []string{"0x" + strings.Repeat("99", 32)}, Data: "0x"}
	tests := []struct {
		name  string
		group []Receipt
		want  string
	}{
		{"valid-mint", validMint, ""},
		{"valid-burn", validBurn, ""},
		{"valid-swap", validSwap, ""},
		{"missing-sync", pairEventCompleteReceipt(pairEventCompleteSync(p.ID, 100, 100), noise, pairEventCompleteSwap(p.ID, 10, 0, 0, 9)), "V2_COMPLETE_EVENT_SYNC_REQUIRED"},
		{"sync-not-adjacent", pairEventCompleteReceipt(pairEventCompleteSync(p.ID, 100, 100), pairEventCompleteSync(p.ID, 110, 91), noise, pairEventCompleteSwap(p.ID, 10, 0, 0, 9)), "V2_COMPLETE_EVENT_SYNC_REQUIRED"},
		{"reserve-diff-one", pairEventCompleteReceipt(pairEventCompleteSync(p.ID, 100, 100), pairEventCompleteSync(p.ID, 111, 91), pairEventCompleteSwap(p.ID, 10, 0, 0, 9)), "V2_COMPLETE_SWAP_RESERVE_DELTA"},
		{"amount-diff-one", pairEventCompleteReceipt(pairEventCompleteSync(p.ID, 100, 100), pairEventCompleteSync(p.ID, 110, 91), pairEventCompleteSwap(p.ID, 11, 0, 0, 9)), "V2_COMPLETE_SWAP_RESERVE_DELTA"},
		{"k-insufficient-one", pairEventCompleteReceipt(pairEventCompleteSync(p.ID, 100, 100), pairEventCompleteSync(p.ID, 110, 90), pairEventCompleteSwap(p.ID, 10, 0, 0, 10)), "V2_COMPLETE_SWAP_INVARIANT"},
		{"lp-transfer-address", pairEventCompleteReceipt(pairEventCompleteSync(p.ID, 100, 100), pairEventCompleteTransfer(p.ID, "0x000000000000000000000000000000000000c004", "0x000000000000000000000000000000000000c002", 1), pairEventCompleteSync(p.ID, 110, 110), pairEventCompleteMint(p.ID, 10, 10)), "V2_COMPLETE_LP_MINT_REQUIRED"},
		{"burned-zero", pairEventCompleteReceipt(pairEventCompleteSync(p.ID, 100, 100), pairEventCompleteTransfer(p.ID, p.ID, pairZeroTopic, 0), pairEventCompleteSync(p.ID, 90, 90), pairEventCompleteBurn(p.ID, 10, 10)), "V2_COMPLETE_LP_BURN_REQUIRED"},
	}
	for _, tc := range tests {
		t.Run("pairEvent-"+tc.name, func(t *testing.T) {
			err := verifyCompleteV2ReceiptTransitions(context.Background(), config.Chain{Pools: []config.PoolConfig{p}}, tc.group)
			if tc.want == "" {
				if err != nil {
					t.Fatalf("valid transition rejected: %v", err)
				}
			} else if err == nil || err.Error() != tc.want {
				t.Fatalf("error=%v want %s", err, tc.want)
			}
		})
	}
}

func pairEventSwapTransition(r *rand.Rand, mode int) (old0, old1, after0, after1, in0, in1, out0, out1 *big.Int) {
	if mode == 1 {
		a, b, c, d, e, f, g, h := pairEventSwapTransition(r, 0)
		return b, a, d, c, f, e, h, g
	}
	old0 = new(big.Int).Add(new(big.Int).Lsh(big.NewInt(1), 80), eventValue(r, 64, false))
	old1 = new(big.Int).Add(new(big.Int).Lsh(big.NewInt(1), 80), eventValue(r, 64, false))
	in0, in1 = new(big.Int).SetUint64(uint64(r.Int63n(1<<32)+1)), new(big.Int).SetUint64(uint64(r.Int63n(1<<32)+1))
	if mode == 0 {
		in1.SetInt64(0)
	}
	if mode == 1 {
		in0.SetInt64(0)
	}
	base0, base1 := new(big.Int).Add(old0, in0), new(big.Int).Add(old1, in1)
	adj0 := new(big.Int).Sub(new(big.Int).Mul(base0, big.NewInt(1000)), new(big.Int).Mul(in0, big.NewInt(3)))
	oldK := new(big.Int).Mul(old0, old1)
	numerator := new(big.Int).Mul(oldK, big.NewInt(1000000))
	need := new(big.Int).Add(numerator, new(big.Int).Sub(adj0, big.NewInt(1)))
	need.Div(need, adj0)
	need.Add(need, new(big.Int).Mul(in1, big.NewInt(3)))
	need.Add(need, big.NewInt(999))
	need.Div(need, big.NewInt(1000))
	if need.Cmp(base1) >= 0 {
		need.Sub(base1, big.NewInt(1))
	}
	out1 = new(big.Int).Sub(base1, need)
	if out1.Sign() <= 0 {
		out1.SetInt64(1)
	}
	after0, after1 = base0, new(big.Int).Sub(base1, out1)
	out0 = big.NewInt(0)
	return
}

func TestPairEventCompleteV2ReceiptTransitions(t *testing.T) {
	p := pairEventCompletePool()
	r := rand.New(rand.NewSource(pairEventSeed + 9200))
	for i := 0; i < 150; i++ {
		old0 := new(big.Int).Add(new(big.Int).Lsh(big.NewInt(1), 100), eventValue(r, 64, false))
		old1 := new(big.Int).Add(new(big.Int).Lsh(big.NewInt(1), 100), eventValue(r, 64, false))
		add0, add1 := eventValue(r, 64, false), eventValue(r, 64, false)
		if add0.Sign() == 0 {
			add0.SetInt64(1)
		}
		if add1.Sign() == 0 {
			add1.SetInt64(1)
		}
		mint := pairEventCompleteReceipt(pairEventCompleteSyncBig(p.ID, old0, old1), pairEventCompleteTransfer(p.ID, pairZeroTopic, pairEventRandomAddress(r), uint64(i+1)), pairEventCompleteSyncBig(p.ID, new(big.Int).Add(old0, add0), new(big.Int).Add(old1, add1)), pairEventCompleteMintBig(p.ID, add0, add1))
		if err := verifyCompleteV2ReceiptTransitions(context.Background(), config.Chain{Pools: []config.PoolConfig{p}}, mint); err != nil {
			t.Fatalf("mint %d: %v", i, err)
		}
		mintBroken := pairEventCompleteReceipt(pairEventCompleteSyncBig(p.ID, old0, old1), pairEventCompleteTransfer(p.ID, pairZeroTopic, pairEventRandomAddress(r), uint64(i+1)), pairEventCompleteSyncBig(p.ID, new(big.Int).Add(old0, add0), new(big.Int).Add(old1, add1)), pairEventCompleteMintBig(p.ID, new(big.Int).Add(add0, big.NewInt(1)), add1))
		if err := verifyCompleteV2ReceiptTransitions(context.Background(), config.Chain{Pools: []config.PoolConfig{p}}, mintBroken); err == nil || err.Error() != "V2_COMPLETE_MINT_RESERVE_DELTA" {
			t.Fatalf("mint amount +/-1 accepted: %v", err)
		}
		mintAddressBroken := pairEventCompleteReceipt(pairEventCompleteSyncBig(p.ID, old0, old1), pairEventCompleteTransfer(p.ID, pairEventRandomAddress(r), pairEventRandomAddress(r), uint64(i+1)), pairEventCompleteSyncBig(p.ID, new(big.Int).Add(old0, add0), new(big.Int).Add(old1, add1)), pairEventCompleteMintBig(p.ID, add0, add1))
		if err := verifyCompleteV2ReceiptTransitions(context.Background(), config.Chain{Pools: []config.PoolConfig{p}}, mintAddressBroken); err == nil || err.Error() != "V2_COMPLETE_LP_MINT_REQUIRED" {
			t.Fatalf("mint address mismatch accepted: %v", err)
		}
		mintReserveBroken := pairEventCompleteReceipt(pairEventCompleteSyncBig(p.ID, old0, old1), pairEventCompleteTransfer(p.ID, pairZeroTopic, pairEventRandomAddress(r), uint64(i+1)), pairEventCompleteSyncBig(p.ID, new(big.Int).Add(new(big.Int).Add(old0, add0), big.NewInt(1)), new(big.Int).Add(old1, add1)), pairEventCompleteMintBig(p.ID, add0, add1))
		if err := verifyCompleteV2ReceiptTransitions(context.Background(), config.Chain{Pools: []config.PoolConfig{p}}, mintReserveBroken); err == nil || err.Error() != "V2_COMPLETE_MINT_RESERVE_DELTA" {
			t.Fatalf("mint reserve +/-1 accepted: %v", err)
		}
		for field := 0; field < 2; field++ {
			badMint := pairEventCompleteReceipt(pairEventCompleteSyncBig(p.ID, old0, old1), pairEventCompleteTransfer(p.ID, pairZeroTopic, pairEventRandomAddress(r), uint64(i+1)), pairEventCompleteSyncBig(p.ID, new(big.Int).Add(old0, add0), new(big.Int).Add(old1, add1)), pairEventReplaceDataWord(pairEventCompleteMintBig(p.ID, add0, add1), field, new(big.Int).Lsh(big.NewInt(1), 112)))
			if err := verifyCompleteV2ReceiptTransitions(context.Background(), config.Chain{Pools: []config.PoolConfig{p}}, badMint); err == nil || err.Error() != "V3_ABI_UNSIGNED_WIDTH" {
				t.Fatalf("mint field %d width mutation returned %v", field, err)
			}
		}
		burn0, burn1 := new(big.Int).Mod(old0, new(big.Int).SetUint64(uint64(i+2))), new(big.Int).Mod(old1, new(big.Int).SetUint64(uint64(i+3)))
		if burn0.Sign() == 0 {
			burn0.SetInt64(1)
		}
		if burn1.Sign() == 0 {
			burn1.SetInt64(1)
		}
		burn := pairEventCompleteReceipt(pairEventCompleteSyncBig(p.ID, old0, old1), pairEventCompleteTransfer(p.ID, p.ID, pairZeroTopic, uint64(i+1)), pairEventCompleteSyncBig(p.ID, new(big.Int).Sub(old0, burn0), new(big.Int).Sub(old1, burn1)), pairEventCompleteBurnBig(p.ID, burn0, burn1))
		if err := verifyCompleteV2ReceiptTransitions(context.Background(), config.Chain{Pools: []config.PoolConfig{p}}, burn); err != nil {
			t.Fatalf("burn %d: %v", i, err)
		}
		burnZero := pairEventCompleteReceipt(pairEventCompleteSyncBig(p.ID, old0, old1), pairEventCompleteTransfer(p.ID, p.ID, pairZeroTopic, 0), pairEventCompleteSyncBig(p.ID, new(big.Int).Sub(old0, burn0), new(big.Int).Sub(old1, burn1)), pairEventCompleteBurnBig(p.ID, burn0, burn1))
		if err := verifyCompleteV2ReceiptTransitions(context.Background(), config.Chain{Pools: []config.PoolConfig{p}}, burnZero); err == nil || err.Error() != "V2_COMPLETE_LP_BURN_REQUIRED" {
			t.Fatalf("burn LP zero accepted: %v", err)
		}
		burnAddressBroken := pairEventCompleteReceipt(pairEventCompleteSyncBig(p.ID, old0, old1), pairEventCompleteTransfer(p.ID, pairEventRandomAddress(r), pairZeroTopic, uint64(i+1)), pairEventCompleteSyncBig(p.ID, new(big.Int).Sub(old0, burn0), new(big.Int).Sub(old1, burn1)), pairEventCompleteBurnBig(p.ID, burn0, burn1))
		if err := verifyCompleteV2ReceiptTransitions(context.Background(), config.Chain{Pools: []config.PoolConfig{p}}, burnAddressBroken); err == nil || err.Error() != "V2_COMPLETE_LP_BURN_REQUIRED" {
			t.Fatalf("burn transfer address mismatch accepted: %v", err)
		}
		for field := 0; field < 2; field++ {
			zeroBurnAmount := pairEventCompleteReceipt(pairEventCompleteSyncBig(p.ID, old0, old1), pairEventCompleteTransfer(p.ID, p.ID, pairZeroTopic, uint64(i+1)), pairEventCompleteSyncBig(p.ID, new(big.Int).Sub(old0, burn0), new(big.Int).Sub(old1, burn1)), pairEventReplaceDataWord(pairEventCompleteBurnBig(p.ID, burn0, burn1), field, big.NewInt(0)))
			if err := verifyCompleteV2ReceiptTransitions(context.Background(), config.Chain{Pools: []config.PoolConfig{p}}, zeroBurnAmount); err == nil || err.Error() != "V2_COMPLETE_LIQUIDITY_AMOUNTS" {
				t.Fatalf("burn field %d zero accepted: %v", field, err)
			}
		}
		burned := new(big.Int).Add(new(big.Int).Lsh(big.NewInt(1), 128), new(big.Int).SetUint64(uint64(i+1)))
		maxProduct := new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 256), big.NewInt(1))
		maxAmount := new(big.Int).Div(maxProduct, burned)
		maxBurn := pairEventCompleteReceipt(pairEventCompleteSyncBig(p.ID, old0, old1), pairEventCompleteTransferBig(p.ID, p.ID, pairZeroTopic, burned), pairEventCompleteSyncBig(p.ID, new(big.Int).Sub(old0, burn0), new(big.Int).Sub(old1, burn1)), pairEventCompleteBurnBig(p.ID, maxAmount, big.NewInt(1)))
		if err := verifyCompleteV2ReceiptTransitions(context.Background(), config.Chain{Pools: []config.PoolConfig{p}}, maxBurn); err != nil {
			t.Fatalf("burn max product rejected: %v", err)
		}
		overflowBurn := pairEventCompleteReceipt(pairEventCompleteSyncBig(p.ID, old0, old1), pairEventCompleteTransferBig(p.ID, p.ID, pairZeroTopic, burned), pairEventCompleteSyncBig(p.ID, new(big.Int).Sub(old0, burn0), new(big.Int).Sub(old1, burn1)), pairEventCompleteBurnBig(p.ID, new(big.Int).Add(maxAmount, big.NewInt(1)), big.NewInt(1)))
		if err := verifyCompleteV2ReceiptTransitions(context.Background(), config.Chain{Pools: []config.PoolConfig{p}}, overflowBurn); err == nil || err.Error() != "V2_COMPLETE_BURN_AMOUNT_OVERFLOW" {
			t.Fatalf("burn product overflow accepted: %v", err)
		}
		old0s, old1s, after0s, after1s, in0, in1, out0, out1 := pairEventSwapTransition(r, i%3)
		swap := pairEventCompleteReceipt(pairEventCompleteSyncBig(p.ID, old0s, old1s), pairEventCompleteSyncBig(p.ID, after0s, after1s), pairEventCompleteSwapBig(p.ID, in0, in1, out0, out1))
		if err := verifyCompleteV2ReceiptTransitions(context.Background(), config.Chain{Pools: []config.PoolConfig{p}}, swap); err != nil {
			t.Fatalf("swap %d: %v", i, err)
		}
		reserveBroken := pairEventCompleteReceipt(pairEventCompleteSyncBig(p.ID, old0s, old1s), pairEventCompleteSyncBig(p.ID, new(big.Int).Add(after0s, big.NewInt(1)), after1s), pairEventCompleteSwapBig(p.ID, in0, in1, out0, out1))
		if err := verifyCompleteV2ReceiptTransitions(context.Background(), config.Chain{Pools: []config.PoolConfig{p}}, reserveBroken); err == nil || err.Error() != "V2_COMPLETE_SWAP_RESERVE_DELTA" {
			t.Fatalf("reserve +/-1 accepted: %v", err)
		}
		amountBroken := pairEventCompleteReceipt(pairEventCompleteSyncBig(p.ID, old0s, old1s), pairEventCompleteSyncBig(p.ID, after0s, after1s), pairEventCompleteSwapBig(p.ID, new(big.Int).Add(in0, big.NewInt(1)), in1, out0, out1))
		if err := verifyCompleteV2ReceiptTransitions(context.Background(), config.Chain{Pools: []config.PoolConfig{p}}, amountBroken); err == nil || err.Error() != "V2_COMPLETE_SWAP_RESERVE_DELTA" {
			t.Fatalf("amount +/-1 accepted: %v", err)
		}
		for field := 0; field < 4; field++ {
			badSwap := pairEventCompleteReceipt(pairEventCompleteSyncBig(p.ID, old0s, old1s), pairEventCompleteSyncBig(p.ID, after0s, after1s), pairEventReplaceDataWord(pairEventCompleteSwapBig(p.ID, in0, in1, out0, out1), field, new(big.Int).Lsh(big.NewInt(1), 112)))
			if err := verifyCompleteV2ReceiptTransitions(context.Background(), config.Chain{Pools: []config.PoolConfig{p}}, badSwap); err == nil || err.Error() != "V3_ABI_UNSIGNED_WIDTH" {
				t.Fatalf("swap field %d width mutation returned %v", field, err)
			}
		}
		criticalAfter1 := new(big.Int).Sub(after1s, big.NewInt(1))
		criticalOut1 := new(big.Int).Add(out1, big.NewInt(1))
		critical := pairEventCompleteReceipt(pairEventCompleteSyncBig(p.ID, old0s, old1s), pairEventCompleteSyncBig(p.ID, after0s, criticalAfter1), pairEventCompleteSwapBig(p.ID, in0, in1, out0, criticalOut1))
		if err := verifyCompleteV2ReceiptTransitions(context.Background(), config.Chain{Pools: []config.PoolConfig{p}}, critical); err == nil || err.Error() != "V2_COMPLETE_SWAP_INVARIANT" {
			t.Fatalf("K critical +1 accepted: %v", err)
		}
		reversed := pairEventCompleteReceipt(pairEventCompleteSwapBig(p.ID, in0, in1, out0, out1), pairEventCompleteSyncBig(p.ID, old0s, old1s), pairEventCompleteSyncBig(p.ID, after0s, after1s))
		if err := verifyCompleteV2ReceiptTransitions(context.Background(), config.Chain{Pools: []config.PoolConfig{p}}, reversed); err == nil || err.Error() != "V2_COMPLETE_EVENT_SYNC_REQUIRED" {
			t.Fatalf("reversed event order accepted: %v", err)
		}
		noise := Log{Address: p.ID, Topics: []string{"0x" + strings.Repeat("99", 32)}, Data: "0x"}
		broken := pairEventCompleteReceipt(pairEventCompleteSyncBig(p.ID, old0s, old1s), pairEventCompleteSyncBig(p.ID, after0s, after1s), noise, pairEventCompleteSwapBig(p.ID, in0, in1, out0, out1))
		if err := verifyCompleteV2ReceiptTransitions(context.Background(), config.Chain{Pools: []config.PoolConfig{p}}, broken); err == nil || err.Error() != "V2_COMPLETE_EVENT_SYNC_REQUIRED" {
			t.Fatalf("nonadjacent accepted: %v", err)
		}
		otherPool := pairEventCompleteReceipt(pairEventCompleteSyncBig(p.ID, old0s, old1s), Log{Address: pairEventRandomAddress(r), Topics: []string{v2SyncTopic}, Data: eventHex(eventWord(after0s), eventWord(after1s))}, pairEventCompleteSwapBig(p.ID, in0, in1, out0, out1))
		if err := verifyCompleteV2ReceiptTransitions(context.Background(), config.Chain{Pools: []config.PoolConfig{p}}, otherPool); err == nil || err.Error() != "V2_COMPLETE_EVENT_SYNC_REQUIRED" {
			t.Fatalf("other-pool Sync corruption accepted: %v", err)
		}
		duplicateSync := pairEventCompleteReceipt(pairEventCompleteSyncBig(p.ID, old0s, old1s), pairEventCompleteSyncBig(p.ID, after0s, after1s), pairEventCompleteSyncBig(p.ID, after0s, after1s), pairEventCompleteSwapBig(p.ID, in0, in1, out0, out1))
		if err := verifyCompleteV2ReceiptTransitions(context.Background(), config.Chain{Pools: []config.PoolConfig{p}}, duplicateSync); err == nil || err.Error() != "V2_COMPLETE_SWAP_RESERVE_DELTA" {
			t.Fatalf("duplicate Sync accepted: %v", err)
		}
		missing := pairEventCompleteReceipt(pairEventCompleteSyncBig(p.ID, old0s, old1s))
		missing = append(missing, pairEventCompleteReceipt(pairEventCompleteSwapBig(p.ID, in0, in1, out0, out1))...)
		if err := verifyCompleteV2ReceiptTransitions(context.Background(), config.Chain{Pools: []config.PoolConfig{p}}, missing); err == nil || err.Error() != "V2_COMPLETE_EVENT_SYNC_REQUIRED" {
			t.Fatalf("missing adjacent Sync accepted: %v", err)
		}
	}
}

func pairEventLogSequence(logs []Log) func(func(uint64, Log) bool) {
	return func(yield func(uint64, Log) bool) {
		for i, log := range logs {
			if !yield(uint64(i), log) {
				return
			}
		}
	}
}

func pairEventLFJBinLog(pool string, bin uint64) Log {
	return Log{Address: pool, Topics: []string{lfjV21SwapTopic, pairEventTopicAddress(pairEventToken0), pairEventTopicAddress(pairEventToken1)}, Data: eventHex(eventWord(new(big.Int).SetUint64(bin)), make([]byte, 32), make([]byte, 32), make([]byte, 32), make([]byte, 32), make([]byte, 32))}
}

func TestPairEventReplayStateChecksCategories(t *testing.T) {
	pair := "0x000000000000000000000000000000000000d001"
	pool := domain.Pool{ChainKey: "evm:1", PoolID: pair, Protocol: "uniswap-v2", Reserve0: "110", Reserve1: "91"}
	matching := pairEventCompleteSync(pair, 110, 91)
	if err := verifyPairReserveEvents(context.Background(), pairEventLogSequence([]Log{matching}), []domain.Pool{pool}); err != nil {
		t.Fatal(err)
	}
	if err := verifyPairReserveEvents(context.Background(), pairEventLogSequence([]Log{matching, matching}), []domain.Pool{pool}); err != nil {
		t.Fatalf("duplicate Sync changed result: %v", err)
	}
	if err := verifyPairReserveEvents(context.Background(), pairEventLogSequence([]Log{matching, {Address: "0x000000000000000000000000000000000000d099", Topics: []string{v2SyncTopic}, Data: matching.Data}}), []domain.Pool{pool}); err != nil {
		t.Fatalf("unrelated address affected state: %v", err)
	}
	wrong := pairEventCompleteSync(pair, 110, 90)
	if err := verifyPairReserveEvents(context.Background(), pairEventLogSequence([]Log{matching, wrong}), []domain.Pool{pool}); err == nil || err.Error() != "V2_SYNC_RESERVE_MISMATCH" {
		t.Fatalf("reversed/final Sync corruption accepted: %v", err)
	}

	lfjID := "0x000000000000000000000000000000000000d002"
	parameters := new(big.Int).Lsh(big.NewInt(7), 232)
	lfjPool := domain.Pool{PoolID: lfjID, Protocol: domain.LfjProtocol, Lfj: &domain.LfjState{Parameters: domain.Amount(parameters.String())}}
	bin7 := pairEventLFJBinLog(lfjID, 7)
	if err := verifyLFJActiveBin(context.Background(), pairEventLogSequence([]Log{bin7, bin7}), []domain.Pool{lfjPool}); err != nil {
		t.Fatalf("duplicate LFJ log changed result: %v", err)
	}
	if err := verifyLFJActiveBin(context.Background(), pairEventLogSequence([]Log{{Address: "0x000000000000000000000000000000000000d099", Topics: []string{lfjV21SwapTopic}, Data: "0x"}, bin7}), []domain.Pool{lfjPool}); err != nil {
		t.Fatalf("unrelated LFJ log affected state: %v", err)
	}
	if err := verifyLFJActiveBin(context.Background(), pairEventLogSequence([]Log{bin7, pairEventLFJBinLog(lfjID, 6)}), []domain.Pool{lfjPool}); err == nil || err.Error() != "LFJ_SWAP_ACTIVE_BIN_MISMATCH" {
		t.Fatalf("reversed LFJ bins accepted: %v", err)
	}
}

func pairEventRandom112(r *rand.Rand) *big.Int {
	v := eventValue(r, 112, false)
	if v.Sign() == 0 {
		v.SetInt64(1)
	}
	return v
}

func TestPairEventReplayStateChecks(t *testing.T) {
	r := rand.New(rand.NewSource(pairEventSeed + 9000))
	for i := 0; i < 100; i++ {
		pair := pairEventRandomAddress(r)
		r0, r1 := pairEventRandom112(r), pairEventRandom112(r)
		pool := domain.Pool{ChainKey: "evm:1", PoolID: pair, Protocol: "uniswap-v2", Reserve0: domain.Amount(r0.String()), Reserve1: domain.Amount(r1.String())}
		matching := Log{Address: pair, Topics: []string{v2SyncTopic}, Data: eventHex(eventWord(r0), eventWord(r1))}
		matching.Index = fmt.Sprintf("0x%x", 1000-i)
		if err := verifyPairReserveEvents(context.Background(), pairEventLogSequence([]Log{matching}), []domain.Pool{pool}); err != nil {
			t.Fatal(err)
		}
		if err := verifyPairReserveEvents(context.Background(), pairEventLogSequence([]Log{matching, matching}), []domain.Pool{pool}); err != nil {
			t.Fatal(err)
		}
		unrelated := matching
		unrelated.Address = pairEventRandomAddress(r)
		if err := verifyPairReserveEvents(context.Background(), pairEventLogSequence([]Log{unrelated, matching}), []domain.Pool{pool}); err != nil {
			t.Fatal(err)
		}
		wrong := matching
		wrong0 := new(big.Int).Add(r0, big.NewInt(1))
		if wrong0.BitLen() > 112 {
			wrong0.Sub(r0, big.NewInt(1))
		}
		wrong.Data = eventHex(eventWord(wrong0), eventWord(r1))
		if err := verifyPairReserveEvents(context.Background(), pairEventLogSequence([]Log{matching, wrong}), []domain.Pool{pool}); err == nil || err.Error() != "V2_SYNC_RESERVE_MISMATCH" {
			t.Fatalf("reserve corruption accepted: %v", err)
		}

		lfjID := pairEventRandomAddress(r)
		bin := uint64(r.Intn(1 << 24))
		params := new(big.Int).Lsh(new(big.Int).SetUint64(bin), 232)
		lfjPool := domain.Pool{PoolID: lfjID, Protocol: domain.LfjProtocol, Lfj: &domain.LfjState{Parameters: domain.Amount(params.String())}}
		good := pairEventLFJBinLog(lfjID, bin)
		good.Index = fmt.Sprintf("0x%x", 1000-i)
		if err := verifyLFJActiveBin(context.Background(), pairEventLogSequence([]Log{good, good}), []domain.Pool{lfjPool}); err != nil {
			t.Fatal(err)
		}
		bad := pairEventLFJBinLog(lfjID, (bin+1)&0xffffff)
		if err := verifyLFJActiveBin(context.Background(), pairEventLogSequence([]Log{good, bad}), []domain.Pool{lfjPool}); err == nil || err.Error() != "LFJ_SWAP_ACTIVE_BIN_MISMATCH" {
			t.Fatalf("bin corruption accepted: %v", err)
		}
	}
}

func TestPairEventBindingAndSequenceCorruptions(t *testing.T) {
	r := rand.New(rand.NewSource(pairEventSeed + 9100))
	pool := pairEventTridentPool()
	for i := 0; i < 100; i++ {
		log := Log{BlockHash: pairEventBlock.Hash, BlockNumber: fmt.Sprintf("0x%x", pairEventBlock.Number), TxHash: pairEventRandomHash(r), TxIndex: fmt.Sprintf("0x%x", 300+i), Index: fmt.Sprintf("0x%x", 70000+i), Address: pool.ID, Topics: []string{tridentSwapTopic, pairEventTopicAddress(pairEventRandomAddress(r)), pairEventTopicAddress(pool.Token0), pairEventTopicAddress(pool.Token1)}, Data: eventHex(eventWord(pairEventRandom112(r)), eventWord(pairEventRandom112(r)))}
		receipt := Receipt{BlockHash: pairEventBlock.Hash, BlockNumber: fmt.Sprintf("0x%x", pairEventBlock.Number), TxHash: log.TxHash, TxIndex: log.TxIndex, Status: "0x1", Logs: []Log{log}}
		if _, err := DecodeTridentSwapFacts(context.Background(), pairEventBlock, []Receipt{receipt}, []config.PoolConfig{pool}); err != nil {
			t.Fatal(err)
		}
		cases := []struct {
			name string
			edit func(*Receipt, *Log)
		}{
			{"block-number", func(r *Receipt, l *Log) { r.BlockNumber = "0x1" }},
			{"receipt-tx-hash", func(r *Receipt, l *Log) { r.TxHash = pairEventRandomHash(rand.New(rand.NewSource(int64(i + 1)))) }},
			{"log-tx-hash", func(r *Receipt, l *Log) { l.TxHash = pairEventRandomHash(rand.New(rand.NewSource(int64(i + 2)))) }},
			{"log-tx-index", func(r *Receipt, l *Log) { l.TxIndex = "0x1" }},
			{"log-block-number", func(r *Receipt, l *Log) { l.BlockNumber = "0x1" }},
		}
		for _, tc := range cases {
			rc := receipt
			rc.Logs = []Log{cloneEventLog(log)}
			tc.edit(&rc, &rc.Logs[0])
			if _, err := DecodeTridentSwapFacts(context.Background(), pairEventBlock, []Receipt{rc}, []config.PoolConfig{pool}); err == nil || err.Error() != "TRIDENT_EVENT_RECEIPT_BINDING" {
				t.Fatalf("%s accepted %v", tc.name, err)
			}
		}
		duplicate := receipt
		duplicate.Logs = []Log{cloneEventLog(log), cloneEventLog(log)}
		if _, err := DecodeTridentSwapFacts(context.Background(), pairEventBlock, []Receipt{duplicate}, []config.PoolConfig{pool}); err == nil || err.Error() != "TRIDENT_SWAP_SEQUENCE" {
			t.Fatalf("duplicate swap log index accepted: %v", err)
		}
	}
}

func TestPairEventBindingAndSequenceCorruptionsCategories(t *testing.T) {
	spec := pairEventTridentSwapSpec()
	log, _ := spec.build(rand.New(rand.NewSource(pairEventSeed)), 0)
	checks := []struct {
		name string
		edit func(*Receipt, *Log)
		want string
	}{
		{"removed", func(r *Receipt, l *Log) { l.Removed = true }, "TRIDENT_EVENT_RECEIPT_BINDING"},
		{"receipt-block-hash", func(r *Receipt, l *Log) { r.BlockHash = "0x" + strings.Repeat("ef", 32) }, "TRIDENT_EVENT_RECEIPT_BINDING"},
		{"log-block-hash", func(r *Receipt, l *Log) { l.BlockHash = "0x" + strings.Repeat("ef", 32) }, "TRIDENT_EVENT_RECEIPT_BINDING"},
		{"receipt-status", func(r *Receipt, l *Log) { r.Status = "0x0" }, "TRIDENT_EVENT_RECEIPT_BINDING"},
		{"receipt-tx-index", func(r *Receipt, l *Log) { r.TxIndex = "0x1" }, "TRIDENT_EVENT_RECEIPT_BINDING"},
	}
	for _, tc := range checks {
		t.Run("pairEvent-"+tc.name, func(t *testing.T) {
			l := cloneEventLog(log)
			r := pairEventTridentReceipt(l)
			tc.edit(&r, &l)
			r.Logs = []Log{l}
			if _, err := DecodeTridentSwapFacts(context.Background(), pairEventBlock, []Receipt{r}, []config.PoolConfig{pairEventTridentPool()}); err == nil || err.Error() != tc.want {
				t.Fatalf("error=%v want %s", err, tc.want)
			}
		})
	}
	second := cloneEventLog(log)
	receipt := pairEventTridentReceipt(log)
	receipt.Logs = []Log{log, second}
	if _, err := DecodeTridentSwapFacts(context.Background(), pairEventBlock, []Receipt{receipt}, []config.PoolConfig{pairEventTridentPool()}); err == nil || err.Error() != "TRIDENT_SWAP_SEQUENCE" {
		t.Fatalf("duplicate swap log index accepted: %v", err)
	}
	liquiditySpec := pairEventTridentLiquiditySpec("binding", "BURN")
	liquidityLog, _ := liquiditySpec.build(rand.New(rand.NewSource(pairEventSeed+1)), 0)
	liquidityReceipt := pairEventTridentReceipt(liquidityLog)
	liquidityReceipt.Logs = []Log{liquidityLog, cloneEventLog(liquidityLog)}
	if _, err := DecodeTridentLiquidityFacts(context.Background(), pairEventBlock, []Receipt{liquidityReceipt}, []config.PoolConfig{pairEventTridentPool()}); err == nil || err.Error() != "TRIDENT_LIQUIDITY_SEQUENCE" {
		t.Fatalf("duplicate liquidity log index accepted: %v", err)
	}
}

func TestPairEventTridentSync256KnownProductionWidth(t *testing.T) {
	pool := pairEventTridentPool()
	for _, tc := range []struct {
		name string
		v    *big.Int
		ok   bool
	}{
		{"max-uint112", new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 112), big.NewInt(1)), true},
		{"bit112", new(big.Int).Lsh(big.NewInt(1), 112), false},
		{"bit200", new(big.Int).Lsh(big.NewInt(1), 200), false},
	} {
		t.Run("pairEvent-"+tc.name, func(t *testing.T) {
			log := Log{BlockHash: pairEventBlock.Hash, BlockNumber: fmt.Sprintf("0x%x", pairEventBlock.Number), TxHash: "0x" + strings.Repeat("12", 32), TxIndex: "0x0", Index: "0x0", Address: pool.ID, Topics: []string{sync256Topic}, Data: eventHex(eventWord(tc.v), eventWord(big.NewInt(1)))}
			_, err := decodeTridentLiquidityFact(pairEventBlock, pairEventTridentReceipt(log), log, pool, "SYNC")
			if tc.ok && err != nil {
				t.Fatalf("uint112 boundary rejected: %v", err)
			}
			if !tc.ok && (err == nil || err.Error() != "V3_ABI_UNSIGNED_WIDTH") {
				t.Fatalf("error=%v want V3_ABI_UNSIGNED_WIDTH", err)
			}
		})
	}
}

func pairEventCompositionReceipts(log Log) []Receipt {
	receipts := make([]Receipt, 3)
	for i := range receipts {
		receipts[i] = Receipt{TxHash: fmt.Sprintf("0x%064x", i+1), TxIndex: fmt.Sprintf("0x%x", i), Logs: []Log{
			{Address: "0x000000000000000000000000000000000000eeee", Topics: []string{"0x" + strings.Repeat("ee", 32)}, Data: "0x"},
			{Address: "0x000000000000000000000000000000000000ffff", Topics: nil, Data: "0x"},
		}}
	}
	syncTopic := v2SyncTopic
	if log.Topics[0] == opStackV2SwapTopic {
		syncTopic = sync256Topic
	}
	sync := Log{Address: log.Address, TxIndex: "0x0", Index: "0x10", Topics: []string{syncTopic}, Data: eventHex(eventWord(big.NewInt(100)), eventWord(big.NewInt(90)))}
	mint := Log{Address: log.Address, TxIndex: "0x0", Index: "0x11", Topics: []string{pairMintTopic, pairEventTopicAddress("0x000000000000000000000000000000000000e004")}, Data: eventHex(eventWord(big.NewInt(10)), eventWord(big.NewInt(10)))}
	burnTopic := pairBurnTopic
	if log.Topics[0] == opStackV2SwapTopic {
		burnTopic = opPairBurnTopic
	}
	burn := Log{Address: log.Address, TxIndex: "0x0", Index: "0x12", Topics: []string{burnTopic, pairEventTopicAddress("0x000000000000000000000000000000000000e004"), pairEventTopicAddress("0x000000000000000000000000000000000000e005")}, Data: eventHex(eventWord(big.NewInt(1)), eventWord(big.NewInt(1)))}
	receipts[0].Logs = append(receipts[0].Logs, sync)
	receipts[1].Logs = append(receipts[1].Logs, log)
	receipts[2].Logs = append(receipts[2].Logs, mint, burn)
	return receipts
}

func TestPairEventCompositionEntrypoints(t *testing.T) {
	variants := []struct {
		name    string
		block   domain.BlockRef
		pool    config.PoolConfig
		topic   string
		version string
	}{
		{"v2", pairEventBlock, config.PoolConfig{ID: "0x000000000000000000000000000000000000e001", Protocol: "uniswap-v2", Token0: pairEventToken0, Token1: pairEventToken1}, V2SwapTopic, domain.LegacyV2SwapDecoder},
		{"op-v2", func() domain.BlockRef { b := pairEventBlock; b.ChainKey = "evm:10"; return b }(), config.PoolConfig{ID: "0x000000000000000000000000000000000000e002", Protocol: "velodrome-v2-volatile", Token0: pairEventToken0, Token1: pairEventToken1, Stable: &config.StablePoolConfig{ExpectedFactory: "0x000000000000000000000000000000000000e003", ExpectedCodeSHA256: strings.Repeat("55", 32)}}, opStackV2SwapTopic, domain.NativeOPStackSwapDecoder},
	}
	for vi, variant := range variants {
		spec := pairEventSwapContextSpec("composition", variant.topic, variant.block, variant.pool, variant.version)
		for i := 0; i < 150; i++ {
			_, want := spec.build(rand.New(rand.NewSource(pairEventSeed+int64(vi*1000+i))), i)
			log, _ := spec.build(rand.New(rand.NewSource(pairEventSeed+int64(vi*1000+i))), i)
			receipts := pairEventCompositionReceipts(log)
			got, err := decodeSwapFactsContext(context.Background(), variant.block, receipts, []config.PoolConfig{variant.pool}, variant.version, false)
			if err != nil || len(got) != 1 || !reflect.DeepEqual(got[0], want) {
				t.Fatalf("%s decodeSwapFactsContext sample %d got=%#v want=%#v err=%v", variant.name, i, got, want, err)
			}
			for _, entry := range []struct {
				name string
				fn   func() (domain.FactBlock, error)
			}{
				{"qualified", func() (domain.FactBlock, error) {
					return decodeQualifiedFacts(context.Background(), variant.block, receipts, []config.PoolConfig{variant.pool}, variant.version+domain.PairLiquidityDecoderSuffix)
				}},
				{"block", func() (domain.FactBlock, error) {
					return decodeBlockFacts(context.Background(), variant.block, receipts, []config.PoolConfig{variant.pool}, variant.version+domain.PairLiquidityDecoderSuffix)
				}},
			} {
				facts, err := entry.fn()
				if err != nil || len(facts.Swaps) != 1 || !reflect.DeepEqual(facts.Swaps[0], want) {
					t.Fatalf("%s %s sample %d got=%#v want=%#v err=%v", variant.name, entry.name, i, facts.Swaps, want, err)
				}
				if entry.name != "swap" {
					wantLiquidity := []domain.LiquidityFact{
						{EventID: fmt.Sprintf("%s/%s/0/16", variant.block.ChainKey, variant.block.Hash), TxHash: "0x0000000000000000000000000000000000000000000000000000000000000001", TxIndex: 0, LogIndex: 16, PoolID: variant.pool.ID, Kind: "SYNC", Token0: pairEventToken0, Token1: pairEventToken1, Amount0: "100", Amount1: "90", AmountUnit: domain.TokenAtomAmountUnit},
						{EventID: fmt.Sprintf("%s/%s/0/17", variant.block.ChainKey, variant.block.Hash), TxHash: "0x0000000000000000000000000000000000000000000000000000000000000003", TxIndex: 0, LogIndex: 17, PoolID: variant.pool.ID, Kind: "MINT", Token0: pairEventToken0, Token1: pairEventToken1, Sender: "0x000000000000000000000000000000000000e004", Amount0: "10", Amount1: "10", AmountUnit: domain.TokenAtomAmountUnit},
						{EventID: fmt.Sprintf("%s/%s/0/18", variant.block.ChainKey, variant.block.Hash), TxHash: "0x0000000000000000000000000000000000000000000000000000000000000003", TxIndex: 0, LogIndex: 18, PoolID: variant.pool.ID, Kind: "BURN", Token0: pairEventToken0, Token1: pairEventToken1, Sender: "0x000000000000000000000000000000000000e004", Recipient: "0x000000000000000000000000000000000000e005", Amount0: "1", Amount1: "1", AmountUnit: domain.TokenAtomAmountUnit},
					}
					if !reflect.DeepEqual(facts.Liquidity, wantLiquidity) {
						t.Fatalf("%s %s sample %d liquidity got=%#v want=%#v", variant.name, entry.name, i, facts.Liquidity, wantLiquidity)
					}
				}
			}
		}
		bad, _ := spec.build(rand.New(rand.NewSource(pairEventSeed+int64(vi*1000))), 0)
		bad.Topics = bad.Topics[:2]
		if swaps, err := decodeSwapFactsContext(context.Background(), variant.block, pairEventCompositionReceipts(bad), []config.PoolConfig{variant.pool}, variant.version, false); err == nil || len(swaps) != 0 {
			t.Fatalf("%s malformed swap decode returned partial facts=%#v err=%v", variant.name, swaps, err)
		}
		facts, err := decodeQualifiedFacts(context.Background(), variant.block, pairEventCompositionReceipts(bad), []config.PoolConfig{variant.pool}, variant.version+domain.PairLiquidityDecoderSuffix)
		if err == nil || len(facts.Swaps) != 0 {
			t.Fatalf("%s malformed block returned partial facts=%#v err=%v", variant.name, facts.Swaps, err)
		}
		blockFacts, err := decodeBlockFacts(context.Background(), variant.block, pairEventCompositionReceipts(bad), []config.PoolConfig{variant.pool}, variant.version+domain.PairLiquidityDecoderSuffix)
		if err == nil || len(blockFacts.Swaps) != 0 {
			t.Fatalf("%s malformed guarded decode returned partial facts=%#v err=%v", variant.name, blockFacts.Swaps, err)
		}
	}
}

func TestPairEventLFJTridentCompositionEntrypoints(t *testing.T) {
	lfjBlock := pairEventBlock
	lfjBlock.ChainKey = "evm:43114"
	lfjPool := pairEventLFJPool()
	for i := 0; i < 150; i++ {
		spec := pairEventLFJContextSpec(domain.AvalancheLFJHistoryDecoder)
		log, want := spec.build(rand.New(rand.NewSource(pairEventSeed+5000+int64(i))), i)
		receipts := pairEventCompositionReceipts(log)
		for _, entry := range []struct {
			name string
			fn   func() (domain.FactBlock, error)
		}{
			{"swap", func() (domain.FactBlock, error) {
				got, err := decodeSwapFactsContext(context.Background(), lfjBlock, receipts, []config.PoolConfig{lfjPool}, domain.AvalancheLFJHistoryDecoder, false)
				return domain.FactBlock{Swaps: got}, err
			}},
			{"qualified", func() (domain.FactBlock, error) {
				return decodeQualifiedFacts(context.Background(), lfjBlock, receipts, []config.PoolConfig{lfjPool}, domain.AvalancheLFJHistoryDecoder+domain.PairLiquidityDecoderSuffix)
			}},
			{"block", func() (domain.FactBlock, error) {
				return decodeBlockFacts(context.Background(), lfjBlock, receipts, []config.PoolConfig{lfjPool}, domain.AvalancheLFJHistoryDecoder+domain.PairLiquidityDecoderSuffix)
			}},
		} {
			facts, err := entry.fn()
			if err != nil || len(facts.Swaps) != 1 || !reflect.DeepEqual(facts.Swaps[0], want) {
				t.Fatalf("LFJ %s sample %d got=%#v want=%#v err=%v", entry.name, i, facts.Swaps, want, err)
			}
		}
	}
	bad, _ := pairEventLFJContextSpec(domain.AvalancheLFJHistoryDecoder).build(rand.New(rand.NewSource(pairEventSeed+5000)), 0)
	bad.Topics = bad.Topics[:2]
	if swaps, err := decodeSwapFactsContext(context.Background(), lfjBlock, pairEventCompositionReceipts(bad), []config.PoolConfig{lfjPool}, domain.AvalancheLFJHistoryDecoder, false); err == nil || len(swaps) != 0 {
		t.Fatalf("LFJ malformed swap decode returned partial facts=%#v err=%v", swaps, err)
	}
	if facts, err := decodeBlockFacts(context.Background(), lfjBlock, pairEventCompositionReceipts(bad), []config.PoolConfig{lfjPool}, domain.AvalancheLFJHistoryDecoder+domain.PairLiquidityDecoderSuffix); err == nil || len(facts.Swaps) != 0 {
		t.Fatalf("LFJ malformed guarded decode returned partial facts=%#v err=%v", facts.Swaps, err)
	}
	if facts, err := decodeQualifiedFacts(context.Background(), lfjBlock, pairEventCompositionReceipts(bad), []config.PoolConfig{lfjPool}, domain.AvalancheLFJHistoryDecoder+domain.PairLiquidityDecoderSuffix); err == nil || len(facts.Swaps) != 0 {
		t.Fatalf("LFJ malformed qualified decode returned partial facts=%#v err=%v", facts.Swaps, err)
	}

	tridentPool := pairEventTridentPool()
	tridentSpec := pairEventTridentSwapSpec()
	for i := 0; i < 150; i++ {
		log, rawWant := tridentSpec.build(rand.New(rand.NewSource(pairEventSeed+6000+int64(i))), i)
		share := rawWant.(TridentSwapFact)
		want := domain.SwapFact{AmountUnit: domain.BentoBoxShareAmountUnit, EventID: share.EventID, TxHash: share.TxHash, TxIndex: share.TxIndex, LogIndex: share.LogIndex, PoolID: share.PoolID, Token0: tridentPool.Token0, Token1: tridentPool.Token1, Amount0In: "0", Amount1In: "0", Amount0Out: "0", Amount1Out: "0"}
		if share.TokenIn == tridentPool.Token0 {
			want.Amount0In, want.Amount1Out = share.InputShares, share.OutputShares
		} else {
			want.Amount1In, want.Amount0Out = share.InputShares, share.OutputShares
		}
		receipt := pairEventTridentReceipt(log)
		tridentSync := Log{BlockHash: pairEventBlock.Hash, BlockNumber: fmt.Sprintf("0x%x", pairEventBlock.Number), TxHash: log.TxHash, TxIndex: log.TxIndex, Index: "0x100", Address: tridentPool.ID, Topics: []string{sync256Topic}, Data: eventHex(eventWord(big.NewInt(100)), eventWord(big.NewInt(90)))}
		tridentMint := Log{BlockHash: pairEventBlock.Hash, BlockNumber: fmt.Sprintf("0x%x", pairEventBlock.Number), TxHash: log.TxHash, TxIndex: log.TxIndex, Index: "0x101", Address: tridentPool.ID, Topics: []string{tridentMintTopic, pairEventTopicAddress("0x000000000000000000000000000000000000e004"), pairEventTopicAddress("0x000000000000000000000000000000000000e005")}, Data: eventHex(eventWord(big.NewInt(10)), eventWord(big.NewInt(10)))}
		tridentBurn := Log{BlockHash: pairEventBlock.Hash, BlockNumber: fmt.Sprintf("0x%x", pairEventBlock.Number), TxHash: log.TxHash, TxIndex: log.TxIndex, Index: "0x102", Address: tridentPool.ID, Topics: []string{tridentBurnTopic, pairEventTopicAddress("0x000000000000000000000000000000000000e004"), pairEventTopicAddress("0x000000000000000000000000000000000000e005")}, Data: eventHex(eventWord(big.NewInt(1)), eventWord(big.NewInt(1)))}
		receipt.Logs = append([]Log{{Address: "0x000000000000000000000000000000000000eeee", Topics: []string{"0x" + strings.Repeat("ee", 32)}, Data: "0x"}, tridentSync, tridentMint, tridentBurn}, receipt.Logs...)
		receipts := []Receipt{receipt, {TxHash: "0x" + strings.Repeat("34", 32), TxIndex: "0x1"}}
		for _, entry := range []struct {
			name string
			fn   func() (domain.FactBlock, error)
		}{
			{"swap", func() (domain.FactBlock, error) {
				got, err := decodeSwapFactsContext(context.Background(), pairEventBlock, receipts, []config.PoolConfig{tridentPool}, domain.LegacyV2SwapDecoder+domain.TridentLiquidityDecoderSuffix, false)
				return domain.FactBlock{Swaps: got}, err
			}},
			{"qualified", func() (domain.FactBlock, error) {
				return decodeQualifiedFacts(context.Background(), pairEventBlock, receipts, []config.PoolConfig{tridentPool}, domain.LegacyV2SwapDecoder+domain.TridentLiquidityDecoderSuffix)
			}},
			{"block", func() (domain.FactBlock, error) {
				return decodeBlockFacts(context.Background(), pairEventBlock, receipts, []config.PoolConfig{tridentPool}, domain.LegacyV2SwapDecoder+domain.TridentLiquidityDecoderSuffix)
			}},
		} {
			facts, err := entry.fn()
			if err != nil || len(facts.Swaps) != 1 || !reflect.DeepEqual(facts.Swaps[0], want) {
				t.Fatalf("Trident %s sample %d got=%#v want=%#v err=%v", entry.name, i, facts.Swaps, want, err)
			}
			if entry.name != "swap" {
				txIndex, _ := strconv.ParseUint(log.TxIndex[2:], 16, 64)
				wantLiquidity := []domain.LiquidityFact{
					{EventID: fmt.Sprintf("%s/%s/%d/256", pairEventBlock.ChainKey, pairEventBlock.Hash, txIndex), TxHash: share.TxHash, TxIndex: txIndex, LogIndex: 256, PoolID: tridentPool.ID, Kind: "SYNC", Token0: tridentPool.Token0, Token1: tridentPool.Token1, Amount0: "100", Amount1: "90", AmountUnit: domain.BentoBoxShareAmountUnit},
					{EventID: fmt.Sprintf("%s/%s/%d/257", pairEventBlock.ChainKey, pairEventBlock.Hash, txIndex), TxHash: share.TxHash, TxIndex: txIndex, LogIndex: 257, PoolID: tridentPool.ID, Kind: "MINT", Token0: tridentPool.Token0, Token1: tridentPool.Token1, Sender: "0x000000000000000000000000000000000000e004", Recipient: "0x000000000000000000000000000000000000e005", Amount0: "10", Amount1: "10", AmountUnit: domain.BentoBoxShareAmountUnit},
					{EventID: fmt.Sprintf("%s/%s/%d/258", pairEventBlock.ChainKey, pairEventBlock.Hash, txIndex), TxHash: share.TxHash, TxIndex: txIndex, LogIndex: 258, PoolID: tridentPool.ID, Kind: "BURN", Token0: tridentPool.Token0, Token1: tridentPool.Token1, Sender: "0x000000000000000000000000000000000000e004", Recipient: "0x000000000000000000000000000000000000e005", Amount0: "1", Amount1: "1", AmountUnit: domain.BentoBoxShareAmountUnit},
				}
				if !reflect.DeepEqual(facts.Liquidity, wantLiquidity) {
					t.Fatalf("Trident %s sample %d liquidity got=%#v want=%#v", entry.name, i, facts.Liquidity, wantLiquidity)
				}
			}
		}
	}
	badTrident, _ := tridentSpec.build(rand.New(rand.NewSource(pairEventSeed+6000)), 0)
	badTrident.Topics = badTrident.Topics[:3]
	badReceipts := []Receipt{pairEventTridentReceipt(badTrident)}
	if swaps, err := decodeSwapFactsContext(context.Background(), pairEventBlock, badReceipts, []config.PoolConfig{tridentPool}, domain.LegacyV2SwapDecoder+domain.TridentLiquidityDecoderSuffix, false); err == nil || len(swaps) != 0 {
		t.Fatalf("Trident malformed swap decode returned partial facts=%#v err=%v", swaps, err)
	}
	if facts, err := decodeBlockFacts(context.Background(), pairEventBlock, badReceipts, []config.PoolConfig{tridentPool}, domain.LegacyV2SwapDecoder+domain.TridentLiquidityDecoderSuffix); err == nil || len(facts.Swaps) != 0 {
		t.Fatalf("Trident malformed guarded decode returned partial facts=%#v err=%v", facts.Swaps, err)
	}
	if facts, err := decodeQualifiedFacts(context.Background(), pairEventBlock, badReceipts, []config.PoolConfig{tridentPool}, domain.LegacyV2SwapDecoder+domain.TridentLiquidityDecoderSuffix); err == nil || len(facts.Swaps) != 0 {
		t.Fatalf("Trident malformed qualified decode returned partial facts=%#v err=%v", facts.Swaps, err)
	}
}

func TestPairEventCorruptionSpecs(t *testing.T) {
	for i, spec := range []eventSpec{
		pairEventSwapAmountSpec("pairEvent-decodeSwapAmounts-v2", V2SwapTopic),
		pairEventSwapAmountSpec("pairEvent-decodeSwapAmounts-op-v2", opStackV2SwapTopic),
		pairEventSwapContextSpec("pairEvent-decodeSwapFactsContext-v2", V2SwapTopic, pairEventBlock, config.PoolConfig{ID: "0x0000000000000000000000000000000000002201", Protocol: "uniswap-v2", Token0: pairEventToken0, Token1: pairEventToken1}, domain.LegacyV2SwapDecoder),
		pairEventSwapContextSpec("pairEvent-decodeSwapFactsContext-op-v2", opStackV2SwapTopic, func() domain.BlockRef { b := pairEventBlock; b.ChainKey = "evm:10"; return b }(), config.PoolConfig{ID: "0x0000000000000000000000000000000000002202", Protocol: "velodrome-v2-volatile", Token0: pairEventToken0, Token1: pairEventToken1, Stable: &config.StablePoolConfig{ExpectedFactory: "0x0000000000000000000000000000000000002203", ExpectedCodeSHA256: strings.Repeat("44", 32)}}, domain.NativeOPStackSwapDecoder),
		pairEventLFJContextSpec(domain.AvalancheLFJHistoryDecoder),
		pairEventLFJContextSpec(domain.AvalancheLFJSettlementDecoder),
		pairEventLFJSpec(),
		pairEventSyncSpec("pairEvent-decodePairSync-112", 112, v2SyncTopic),
		pairEventSyncSpec("pairEvent-decodePairSync-256", 256, sync256Topic),
		pairEventLiquiditySpec("pairEvent-decodePairLiquidity-mint", false, "MINT"),
		pairEventLiquiditySpec("pairEvent-decodePairLiquidity-burn", false, "BURN"),
		pairEventLiquiditySpec("pairEvent-decodePairLiquidity-op-burn", true, "BURN"),
		pairEventTridentSwapSpec(),
		pairEventTridentSwapFactsSpec(),
		pairEventTridentLiquiditySpec("pairEvent-decodeTridentLiquidity-mint", "MINT"),
		pairEventTridentLiquiditySpec("pairEvent-decodeTridentLiquidity-burn", "BURN"),
		pairEventTridentLiquiditySpec("pairEvent-decodeTridentLiquidity-sync256", "SYNC"),
		pairEventTridentLiquidityFactsSpec("pairEvent-DecodeTridentLiquidityFacts-mint", "MINT"),
		pairEventTridentLiquidityFactsSpec("pairEvent-DecodeTridentLiquidityFacts-burn", "BURN"),
		pairEventTridentLiquidityFactsSpec("pairEvent-DecodeTridentLiquidityFacts-sync256", "SYNC"),
	} {
		runEventSpec(t, spec, pairEventSeed+int64(i))
	}
}
