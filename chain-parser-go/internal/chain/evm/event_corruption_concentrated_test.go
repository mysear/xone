package evm

// These specs exercise the concentrated-event decoders with independently
// encoded ABI words.  The generic harness supplies the one-field mutations and
// rejects panics, changed results, and accidental sample reuse.

import (
	"context"
	"encoding/hex"
	"fmt"
	"iter"
	"math/big"
	"math/rand"
	"reflect"
	"strings"
	"testing"

	"golang.org/x/crypto/sha3"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

func clEventWordInt(i *big.Int) []byte { return eventWord(i) }

func clEventCombinedFee(lp uint32, protocol uint64) uint64 {
	return uint64(lp) + protocol - uint64(lp)*protocol/1_000_000
}

// Generated independently with an integer TickMath script using Q128.128
// constants and the Uniswap reciprocal/round-up rule, then copied here as
// decimal Q96 constants.  No production price helper is called by the specs.
var clEventTickPriceTable = map[int32]string{
	-887272: "4295128739",
	-887271: "4295343490",
	-60:     "78990846045029531151608375686",
	-1:      "79224201403219477170569942574",
	0:       "79228162514264337593543950336",
	1:       "79232123823359799118286999568",
	2:       "79236085330515764027303304732",
	3:       "79240047035742135098198828268",
	4:       "79244008939048815603706035062",
	5:       "79247971040445709311708648151",
	6:       "79251933339942720485266405666",
	7:       "79255895837549753882639819015",
	8:       "79259858533276714757314932306",
	9:       "79263821427133508858028082997",
	10:      "79267784519130042428790663799",
	11:      "79271747809276222208913885806",
	12:      "79275711297581955433033542866",
	13:      "79279674984057149831134777194",
	14:      "79283638868711713628576846220",
	15:      "79287602951555555546117890672",
	16:      "79291567232598584799939703905",
	17:      "79295531711850711101672502461",
	18:      "79299496389321844658419697875",
	19:      "79303461265021896172782669711",
	20:      "79307426338960776842885539845",
	21:      "79311391611148398362399947978",
	22:      "79315357081594672920569828399",
	23:      "79319322750309513202236187973",
	24:      "79323288617302832387861885382",
	25:      "79327254682584544153556411592",
	26:      "79331220946164562671100671570",
	27:      "79335187408052802607971767233",
	28:      "79339154068259179127367781637",
	29:      "79343120926793607888232564410",
	30:      "79347087983666005045280518415",
	31:      "79351055238886287249021387666",
	32:      "79355022692464371645785046467",
	33:      "79358990344410175877746289805",
	34:      "79362958194733618082949624972",
	35:      "79366926243444616895334064434",
	36:      "79370894490553091444757919934",
	37:      "79374862936068961357023597840",
	38:      "79378831580002146753902395726",
	39:      "79382800422362568253159300200",
	40:      "79386769463160146968577785966",
	41:      "79390738702404804509984616130",
	42:      "79394708140106462983274643745",
	43:      "79398677776275044990435614592",
	44:      "79402647610920473629572971209",
	45:      "79406617644052672494934658153",
	46:      "79410587875681565676935928506",
	47:      "79414558305817077762184151619",
	48:      "79418528934469133833503622099",
	49:      "79422499761647659469960370034",
	50:      "79426470787362580746886972461",
	51:      "79430442011623824235907366071",
	52:      "79434413434441317004961661158",
	53:      "79438385055824986618330956808",
	54:      "79442356875784761136662157325",
	55:      "79446328894330569116992789903",
	56:      "79450301111472339612775823540",
	57:      "79454273527220002173904489182",
	58:      "79458246141583486846737101123",
	59:      "79462218954572724174121879631",
	60:      "79466191966197645195421774833",
	61:      "79470165176468181446539291819",
	62:      "79474138585394264959941317010",
	63:      "79478112192985828264683945749",
	64:      "79482085999252804386437311142",
	65:      "79486060004205126847510414143",
	66:      "79490034207852729666875954873",
	67:      "79494008610205547360195165185",
	68:      "79497983211273514939842642469",
	69:      "79501958011066567914931184701",
	70:      "79505933009594642291336626733",
	71:      "79509908206867674571722677820",
	72:      "79513883602895601755565760395",
	73:      "79517859197688361339179850087",
	74:      "79521834991255891315741316971",
	75:      "79525810983608130175313768072",
	76:      "79529787174755016904872891103",
	77:      "79533763564706490988331299449",
	78:      "79537740153472492406563378392",
	79:      "79541716941062961637430132579",
	80:      "79545693927487839655804034730",
	81:      "79549671112757067933593875592",
	82:      "79553648496880588439769615134",
	83:      "79557626079868343640387234980",
	84:      "79561603861730276498613592095",
	85:      "79565581842476330474751273703",
	86:      "79569560022116449526263453454",
	87:      "79573538400660578107798748831",
	88:      "79577516978118661171216079800",
	89:      "79581495754500644165609528706",
	90:      "79585474729816473037333201408",
	91:      "79589453904076094230026089659",
	92:      "79593433277289454684636934728",
	93:      "79597412849466501839449092267",
	94:      "79601392620617183630105398421",
	95:      "79605372590751448489633037177",
	96:      "79609352759879245348468408961",
	97:      "79613333128010523634482000480",
	98:      "79617313695155233273003255802",
	99:      "79621294461323324686845448680",
	100:     "79625275426524748796330556128",
	101:     "79629256590769457019314133225",
	102:     "79633237954067401271210189183",
	103:     "79637219516428533965016064639",
	104:     "79641201277862808011337310202",
	105:     "79645183238380176818412566245",
	106:     "79649165397990594292138443933",
	107:     "79653147756704014836094407502",
	108:     "79657130314530393351567657778",
	109:     "79661113071479685237578016942",
	110:     "79665096027561846390902814543",
	111:     "79669079182786833206101774744",
	112:     "79673062537164602575541904825",
	113:     "79677046090705111889422384922",
	114:     "79681029843418319035799459015",
	115:     "79685013795314182400611327160",
	116:     "79688997946402660867703038961",
	117:     "79692982296693713818851388293",
	118:     "79696966846197301133789809265",
	119:     "79700951594923383190233273432",
	120:     "79704936542881920863903188246",
	121:     "79708921690082875528552296759",
	122:     "79712907036536209055989578565",
	123:     "79716892582251883816105151989",
	124:     "79720878327239862676895177523",
	125:     "79724864271510109004486762504",
	126:     "79728850415072586663162867040",
	127:     "79732836757937260015387211180",
	128:     "79736823300114093921829183327",
	129:     "79740810041613053741388749901",
	130:     "79744796982444105331221366245",
	131:     "79748784122617215046762888776",
	132:     "79752771462142349741754488382",
	133:     "79756759001029476768267565065",
	134:     "79760746739288563976728663831",
	135:     "79764734676929579715944391822",
	136:     "79768722813962492833126336697",
	137:     "79772711150397272673915986261",
	138:     "79776699686243889082409649331",
	139:     "79780688421512312401183377859",
	140:     "79784677356212513471317890296",
	141:     "79788666490354463632423496197",
	142:     "79792655823948134722665022085",
	143:     "79796645357003499078786738547",
	144:     "79800635089530529536137288587",
	145:     "79804625021539199428694617221",
	146:     "79808615153039482589090902316",
	147:     "79812605484041353348637486682",
	148:     "79816596014554786537349811406",
	149:     "79820586744589757483972350431",
	887210:  "1456923459513174888177096659913351959389623495732",
	887271:  "1461373636630004318706518188784493106690254656249",
	887272:  "1461446703485210103287273052203988822378723970342",
}

func clEventTickPrice(tick int32) *big.Int {
	v, ok := clEventTickPriceTable[tick]
	if !ok {
		panic(fmt.Sprintf("missing independent tick table value %d", tick))
	}
	n, ok := new(big.Int).SetString(v, 10)
	if !ok {
		panic("invalid independent tick table")
	}
	return n
}

func clEventTableTicks() []int32 {
	ticks := make([]int32, 150)
	for i := range ticks {
		ticks[i] = int32(i)
	}
	return ticks
}

func clEventPaddedAddress(i int) string {
	return clEventAddressWord(clEventHighAddress(i))
}

func clEventAddress(i int) string {
	return clEventHighAddress(i)
}

// clEventIndependentSingletonPoolID mirrors the ABI key construction in the
// test itself and keeps expected pool IDs independent of production code.
func clEventIndependentSingletonPoolID(protocol, manager, token0, token1 string, fee uint32, spacing int32, parameters string) string {
	word := func(s string) []byte {
		b, err := hex.DecodeString(strings.TrimPrefix(s, "0x"))
		if err != nil || len(b) > 32 {
			panic("bad singleton word")
		}
		return append(make([]byte, 32-len(b)), b...)
	}
	number := func(n uint64) []byte { return new(big.Int).SetUint64(n).FillBytes(make([]byte, 32)) }
	key := append(word(token0), word(token1)...)
	if protocol == "uniswap-v4" {
		key = append(key, number(uint64(fee))...)
		key = append(key, number(uint64(spacing))...)
		key = append(key, make([]byte, 32)...)
	} else {
		key = append(key, make([]byte, 32)...)
		key = append(key, word(manager)...)
		key = append(key, number(uint64(fee))...)
		key = append(key, word(parameters)...)
	}
	h := sha3.NewLegacyKeccak256()
	_, _ = h.Write(key)
	return "0x" + hex.EncodeToString(h.Sum(nil))
}

func clEventHighAddress(i int) string {
	n := new(big.Int).SetUint64(uint64(i) + 1)
	n.Lsh(n, 96)
	n.Or(n, new(big.Int).SetUint64(uint64(0x123456789+i)))
	return "0x" + hex.EncodeToString(n.FillBytes(make([]byte, 20)))
}

func clEventIndependentEventID(block domain.BlockRef, tx, index uint64) string {
	return fmt.Sprintf("%s/%s/%d/%d", block.ChainKey, block.Hash, tx, index)
}

func clEventAddressWord(address string) string {
	b, err := hex.DecodeString(strings.TrimPrefix(address, "0x"))
	if err != nil || len(b) != 20 {
		panic("invalid independent address")
	}
	return eventHex(append(make([]byte, 12), b...))
}

func clEventEntryPool(protocol string, i int) config.PoolConfig {
	id := clEventHighAddress(100 + i)
	factory := clEventHighAddress(200 + i)
	code := fmt.Sprintf("%064x", i+1)
	pool := config.PoolConfig{ID: id, Protocol: protocol, Token0: clEventHighAddress(300 + i*2), Token1: clEventHighAddress(301 + i*2)}
	switch protocol {
	case "pancake-v3":
		pool.V3 = &config.V3PoolConfig{ExpectedFactory: factory, ExpectedCodeSHA256: code}
	case "aerodrome-slipstream":
		pool.V3 = &config.V3PoolConfig{ExpectedFactory: factory, ExpectedFactoryCodeSHA256: code, ExpectedCodeSHA256: fmt.Sprintf("%064x", i+2)}
	default:
		pool.V3 = &config.V3PoolConfig{ExpectedFactory: factory, ExpectedCodeSHA256: code}
	}
	return pool
}

func clEventSwapEntrySpec(protocol string, clSwap bool) eventSpec {
	pancake := protocol == "pancake-v3"
	topic, words, version := v3SwapTopic, 5, domain.NativeUniswapV3SwapDecoder
	chain := "evm:1"
	if pancake {
		topic, words, version, chain = pancakeV3SwapTopic, 7, domain.NativeBNBPancakeSwapDecoder, "evm:56"
	} else if protocol == "aerodrome-slipstream" {
		version, chain = domain.NativeSlipstreamSwapDecoder, "evm:8453"
	}
	name := fmt.Sprintf("clEventDecodeSwapFactsContext_%s_cl%d", strings.ReplaceAll(protocol, "-", "_"), clEventBoolInt(clSwap))
	fields := []eventField{{name: "sender", topic: 1, bits: 160}, {name: "recipient", topic: 2, bits: 160},
		{name: "amount0", topic: -1, word: 0, bits: 256, signed: true}, {name: "amount1", topic: -1, word: 1, bits: 256, signed: true},
		{name: "price", topic: -1, word: 2, bits: 160}, {name: "liquidity", topic: -1, word: 3, bits: 128}, {name: "tick", topic: -1, word: 4, bits: 24, signed: true}}
	if pancake {
		fields = append(fields, eventField{name: "protocol-fee0", topic: -1, word: 5, bits: 128}, eventField{name: "protocol-fee1", topic: -1, word: 6, bits: 128})
	}
	return eventSpec{name: name, topics: 3, words: words, fields: fields,
		build: func(r *rand.Rand, i int) (Log, any) {
			pool := clEventEntryPool(protocol, 0)
			block := domain.BlockRef{ChainKey: chain, Hash: "0x" + strings.Repeat("ab", 32)}
			tx, index := uint64(i%7), uint64(i*3+1)
			return clEventProtocolRandomLog(pool, topic, pancake, r, tx, index, block, clSwap)
		},
		decode: func(l Log) (any, error) {
			pool := clEventEntryPool(protocol, 0)
			block := domain.BlockRef{ChainKey: chain, Hash: "0x" + strings.Repeat("ab", 32)}
			facts, err := decodeSwapFactsContext(context.Background(), block, []Receipt{{Logs: []Log{l}}}, []config.PoolConfig{pool}, version, clSwap)
			if err != nil {
				return nil, err
			}
			if len(l.Topics) == 0 {
				return nil, fmt.Errorf("SKIPPED")
			}
			if len(facts) == 0 {
				panic("known event silently skipped")
			}
			return facts[0], nil
		},
	}
}

func clEventCLLiquidityEntrySpec(kind string) eventSpec {
	pool := clEventEntryPool("uniswap-v3", 0)
	block := domain.BlockRef{ChainKey: "evm:1", Hash: "0x" + strings.Repeat("ab", 32)}
	mint := kind == "MINT"
	initialize := kind == "INITIALIZE"
	words, topics := 3, 4
	if mint {
		words = 4
	}
	if initialize {
		words, topics = 2, 1
	}
	fields := []eventField{}
	if !initialize {
		fields = append(fields, eventField{name: "owner", topic: 1, bits: 160}, eventField{name: "lower", topic: 2, bits: 24, signed: true}, eventField{name: "upper", topic: 3, bits: 24, signed: true})
		if mint {
			fields = append(fields, eventField{name: "sender", topic: -1, word: 0, bits: 160})
		}
		liquidityWord := 0
		if mint {
			liquidityWord = 1
		}
		fields = append(fields, eventField{name: "liquidity", topic: -1, word: liquidityWord, bits: 128})
		for i := liquidityWord + 1; i < words; i++ {
			fields = append(fields, eventField{name: fmt.Sprintf("amount%d", i-liquidityWord-1), topic: -1, word: i, bits: 256})
		}
	} else {
		fields = append(fields, eventField{name: "price", topic: -1, word: 0, bits: 160}, eventField{name: "tick", topic: -1, word: 1, bits: 24, signed: true})
	}
	semantic := map[string]func(*rand.Rand, *Log){}
	if !initialize {
		semantic["reversed-range"] = func(_ *rand.Rand, l *Log) { l.Topics[2], l.Topics[3] = l.Topics[3], l.Topics[2] }
		semantic["equal-range"] = func(_ *rand.Rand, l *Log) { l.Topics[3] = l.Topics[2] }
		semantic["lower-out-of-range"] = func(_ *rand.Rand, l *Log) { l.Topics[2] = eventHex(eventWord(big.NewInt(int64(domain.MinV3Tick - 1)))) }
		semantic["upper-out-of-range"] = func(_ *rand.Rand, l *Log) { l.Topics[3] = eventHex(eventWord(big.NewInt(int64(domain.MaxV3Tick + 1)))) }
	}
	return eventSpec{name: "clEventDecodeCLLiquidity_" + kind, topics: topics, words: words, fields: fields,
		build: func(r *rand.Rand, i int) (Log, any) {
			tx, index := uint64(i%5), uint64(i*2+1)
			log := Log{Address: pool.ID, TxIndex: fmt.Sprintf("0x%x", tx), Index: fmt.Sprintf("0x%x", index), Topics: nil}
			receiptHash := "0x" + strings.Repeat("cd", 32)
			var want domain.LiquidityFact
			want.EventID, want.TxHash, want.TxIndex, want.LogIndex = clEventIndependentEventID(block, tx, index), receiptHash, tx, index
			want.PoolID, want.Token0, want.Token1, want.AmountUnit = pool.ID, pool.Token0, pool.Token1, domain.TokenAtomAmountUnit
			if initialize {
				tick := clEventTableTicks()[i%150]
				price := clEventTickPrice(tick)
				log.Topics = []string{v3InitializeTopic}
				log.Data = eventHex(eventWord(price), eventWord(big.NewInt(int64(tick))))
				want.Kind, want.Amount0, want.Amount1 = "INITIALIZE", "0", "0"
				want.Initialization = &domain.ConcentratedSwapState{SqrtPriceX96: domain.Amount(price.String()), Tick: tick, Liquidity: "0"}
				return log, struct {
					Fact    domain.LiquidityFact
					Receipt string
				}{want, receiptHash}
			}
			lower, upper := int32(-60), int32(60)
			owner := clEventAddressWord(clEventHighAddress(500 + i))
			log.Topics = []string{v3MintTopic, owner, eventHex(eventWord(big.NewInt(int64(lower)))), eventHex(eventWord(int64Big(upper)))}
			liquidity := new(big.Int).SetUint64(uint64(i + 1))
			amount0, amount1 := new(big.Int).SetUint64(uint64(i+2)), new(big.Int).SetUint64(uint64(i+3))
			if mint {
				sender := clEventHighAddress(600 + i)
				senderBytes, _ := hex.DecodeString(strings.TrimPrefix(sender, "0x"))
				log.Data = eventHex(eventWord(new(big.Int).SetBytes(senderBytes)), eventWord(liquidity), eventWord(amount0), eventWord(amount1))
				want.Kind, want.Sender = "MINT", sender
			} else {
				log.Topics[0] = v3BurnTopic
				log.Data = eventHex(eventWord(liquidity), eventWord(amount0), eventWord(amount1))
				want.Kind = "BURN"
			}
			want.Concentrated = &domain.ConcentratedLiquidityChange{Owner: strings.ToLower("0x" + strings.TrimPrefix(owner, "0x")[24:]), TickLower: lower, TickUpper: upper, Liquidity: domain.Amount(liquidity.String())}
			want.Amount0, want.Amount1 = domain.Amount(amount0.String()), domain.Amount(amount1.String())
			return log, struct {
				Fact    domain.LiquidityFact
				Receipt string
			}{want, receiptHash}
		},
		decode: func(l Log) (any, error) {
			facts, err := decodeCLLiquidity(context.Background(), block, []Receipt{{TxHash: "0x" + strings.Repeat("cd", 32), Logs: []Log{l}}}, []config.PoolConfig{pool}, domain.NativeUniswapV3SwapDecoder, !initialize, initialize)
			if err != nil {
				return nil, err
			}
			if len(l.Topics) == 0 {
				return nil, fmt.Errorf("SKIPPED")
			}
			if len(facts) == 0 {
				panic("known event silently skipped")
			}
			return struct {
				Fact    domain.LiquidityFact
				Receipt string
			}{facts[0], "0x" + strings.Repeat("cd", 32)}, nil
		},
		semantic: semantic,
	}
}

func int64Big(v int32) *big.Int { return big.NewInt(int64(v)) }

func clEventSingletonEntryPool(infinity bool) config.PoolConfig {
	manager := "0x" + strings.Repeat("ab", 20)
	token0, token1 := clEventHighAddress(0x101), clEventHighAddress(0x202)
	if infinity {
		id := "0x815f4d2634d6428135e3d22cd8871603c621ab1f31a7bfaa101e671bb01b01e8"
		params := fmt.Sprintf("0x%064x", int64(60)<<16)
		return config.PoolConfig{ID: manager + "/" + id, Protocol: "pancake-infinity-cl", Token0: token0, Token1: token1, FeeNumerator: 3000, FeeDenominator: 1_000_000, SingletonCL: &config.SingletonCLPoolConfig{Manager: manager, ExpectedManagerCodeSHA256: strings.Repeat("7", 64), PoolID: id, LPFee: 3000, TickSpacing: 60, Parameters: params}}
	}
	id := "0xe07854b01527da203fcf3a5bf8ab0de1a1bc48fc0a910136873a005aa5f84944"
	return config.PoolConfig{ID: manager + "/" + id, Protocol: "uniswap-v4", Token0: token0, Token1: token1, FeeNumerator: 3000, FeeDenominator: 1_000_000, SingletonCL: &config.SingletonCLPoolConfig{Manager: manager, ExpectedManagerCodeSHA256: strings.Repeat("7", 64), PoolID: id, LPFee: 3000, TickSpacing: 60}}
}

func clEventSingletonAddressIndependent(topic string) string {
	if len(topic) != 66 {
		return ""
	}
	return "0x" + strings.ToLower(topic[26:])
}

func clEventSingletonEntrySpec(kind string, infinity bool) eventSpec {
	pool := clEventSingletonEntryPool(infinity)
	manager := pool.SingletonCL.Manager
	topic := v4HistorySwapTopic
	if infinity {
		topic = infinityCLHistorySwapTopic
	}
	if kind == "position" {
		topic = v4HistoryModifyLiquidityTopic
	}
	if kind == "initialize" {
		if infinity {
			topic = infinityCLHistoryInitializeTopic
		} else {
			topic = v4HistoryInitializeTopic
		}
	}
	words, topics := 6, 3
	if kind == "position" {
		words = 4
	}
	if infinity && kind == "swap" {
		words = 7
	}
	if kind == "initialize" {
		words, topics = 5, 4
	}
	fields := []eventField{{name: "pool", topic: 1, bits: 256}}
	if kind == "swap" {
		fields = append(fields, eventField{name: "caller", topic: 2, bits: 160}, eventField{name: "delta0", topic: -1, word: 0, bits: 128, signed: true}, eventField{name: "delta1", topic: -1, word: 1, bits: 128, signed: true}, eventField{name: "price", topic: -1, word: 2, bits: 160}, eventField{name: "liquidity", topic: -1, word: 3, bits: 128}, eventField{name: "tick", topic: -1, word: 4, bits: 24, signed: true}, eventField{name: "fee", topic: -1, word: 5, bits: 24})
		if infinity {
			fields = append(fields, eventField{name: "protocol-fee", topic: -1, word: 6, bits: 16})
		}
	} else if kind == "position" {
		fields = append(fields, eventField{name: "owner", topic: 2, bits: 160}, eventField{name: "lower", topic: -1, word: 0, bits: 24, signed: true}, eventField{name: "upper", topic: -1, word: 1, bits: 24, signed: true}, eventField{name: "delta", topic: -1, word: 2, bits: 128, signed: true}, eventField{name: "salt", topic: -1, word: 3, bits: 256})
	} else {
		fields = append(fields, eventField{name: "token0", topic: 2, bits: 160}, eventField{name: "token1", topic: 3, bits: 160}, eventField{name: "word0", topic: -1, word: 0, bits: 256}, eventField{name: "word1", topic: -1, word: 1, bits: 256}, eventField{name: "word2", topic: -1, word: 2, bits: 256}, eventField{name: "price", topic: -1, word: 3, bits: 160}, eventField{name: "tick", topic: -1, word: 4, bits: 24, signed: true})
	}
	return eventSpec{name: fmt.Sprintf("clEventDecodeSingletonHistory_%s_%d", kind, btoi(infinity)), topics: topics, words: words, fields: fields,
		build: func(r *rand.Rand, i int) (Log, any) {
			tx, index := uint64(i%4), uint64(i*2+1)
			receiptHash := "0x" + strings.Repeat("cd", 32)
			base := domain.LiquidityFact{EventID: fmt.Sprintf("//%d/%d", tx, index), TxHash: receiptHash, TxIndex: tx, LogIndex: index, PoolID: pool.ID, Token0: pool.Token0, Token1: pool.Token1}
			if kind == "initialize" {
				base.AmountUnit = domain.TokenAtomAmountUnit
			}
			if kind == "swap" {
				var d0, d1 *big.Int
				switch i % 6 {
				case 0:
					d0, d1 = big.NewInt(-1), big.NewInt(1)
				case 1:
					d0, d1 = big.NewInt(1), big.NewInt(-1)
				case 2:
					d0, d1 = big.NewInt(0), new(big.Int).Neg(new(big.Int).Lsh(big.NewInt(1), 127))
				case 3:
					d0, d1 = new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 127), big.NewInt(1)), big.NewInt(-1)
				case 4:
					d0, d1 = new(big.Int).Neg(new(big.Int).Lsh(big.NewInt(1), 127)), new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 127), big.NewInt(1))
				default:
					d0 = new(big.Int).Rand(r, new(big.Int).Lsh(big.NewInt(1), 127))
					d0.Add(d0, big.NewInt(1))
					d1 = new(big.Int).Neg(new(big.Int).Rand(r, new(big.Int).Lsh(big.NewInt(1), 127)))
					if d1.Sign() == 0 {
						d1.SetInt64(-1)
					}
				}
				fee := uint64(3000 + i%998)
				pf := uint64(0)
				if infinity {
					switch i % 8 {
					case 0:
						pf = 0
					case 1:
						pf = 1
					case 2:
						pf = 3999
					case 3:
						pf = 4000
					default:
						pf = uint64(2 + r.Intn(3999))
					}
					fee = clEventCombinedFee(3000, pf)
				}
				ticks := clEventTableTicks()
				tick := ticks[i%len(ticks)]
				price := clEventTickPrice(tick)
				liq := new(big.Int).Rand(r, new(big.Int).Lsh(big.NewInt(1), 128))
				vals := [][]byte{eventWord(d0), eventWord(d1), eventWord(price), eventWord(liq), eventWord(big.NewInt(int64(tick))), eventWord(new(big.Int).SetUint64(fee))}
				if infinity {
					vals = append(vals, eventWord(new(big.Int).SetUint64(pf)))
				}
				log := Log{Address: manager, TxIndex: fmt.Sprintf("0x%x", tx), Index: fmt.Sprintf("0x%x", index), Topics: []string{topic, pool.SingletonCL.PoolID, clEventAddressWord(clEventHighAddress(700 + i))}, Data: eventHex(vals...)}
				amounts := [4]domain.Amount{"0", "0", "0", "0"}
				if d0.Sign() < 0 {
					amounts[0] = domain.Amount(new(big.Int).Neg(d0).String())
				} else {
					amounts[2] = domain.Amount(d0.String())
				}
				if d1.Sign() < 0 {
					amounts[1] = domain.Amount(new(big.Int).Neg(d1).String())
				} else {
					amounts[3] = domain.Amount(d1.String())
				}
				fact := domain.SwapFact{EventID: base.EventID, TxHash: receiptHash, TxIndex: tx, LogIndex: index, PoolID: pool.ID, Token0: pool.Token0, Token1: pool.Token1, Amount0In: amounts[0], Amount1In: amounts[1], Amount0Out: amounts[2], Amount1Out: amounts[3], Concentrated: &domain.ConcentratedSwapState{SqrtPriceX96: domain.Amount(price.String()), Tick: tick, Liquidity: domain.Amount(liq.String())}}
				if infinity {
					fact.InfinityFee = &domain.InfinityCLHistoryFee{TotalPips: uint32(fee), ProtocolPips: uint32(pf)}
				}
				return Log{Address: log.Address, TxIndex: log.TxIndex, Index: log.Index, Topics: log.Topics, Data: log.Data}, fact
			}
			if kind == "position" {
				lower, upper := int32(-60), int32(60)
				delta := big.NewInt(int64(i + 1))
				owner := clEventAddressWord(clEventHighAddress(800 + i))
				salt := new(big.Int).SetUint64(uint64(i + 9))
				log := Log{Address: manager, TxIndex: fmt.Sprintf("0x%x", tx), Index: fmt.Sprintf("0x%x", index), Topics: []string{topic, pool.SingletonCL.PoolID, owner}, Data: eventHex(eventWord(big.NewInt(int64(lower))), eventWord(big.NewInt(int64(upper))), eventWord(delta), eventWord(salt))}
				change := &domain.SingletonPositionChange{Owner: clEventSingletonAddressIndependent(owner), Salt: eventHex(eventWord(salt)), TickLower: lower, TickUpper: upper, LiquidityDelta: delta.String()}
				if infinity {
					base.InfinityCLPosition = change
				} else {
					base.V4Position = change
				}
				base.Kind = "MODIFY_LIQUIDITY"
				return log, base
			}
			ticks := clEventTableTicks()
			tick := ticks[i%len(ticks)]
			price := clEventTickPrice(tick)
			zero := eventWord(big.NewInt(0))
			fee := eventWord(big.NewInt(3000))
			spacing := eventWord(big.NewInt(60))
			params := eventWord(new(big.Int).SetUint64(uint64(60 << 16)))
			vals := [][]byte{fee, spacing, zero, eventWord(price), eventWord(big.NewInt(int64(tick)))}
			if infinity {
				vals = [][]byte{zero, fee, params, eventWord(price), eventWord(big.NewInt(int64(tick)))}
			}
			log := Log{Address: manager, TxIndex: fmt.Sprintf("0x%x", tx), Index: fmt.Sprintf("0x%x", index), Topics: []string{topic, pool.SingletonCL.PoolID, clEventAddressWord(pool.Token0), clEventAddressWord(pool.Token1)}, Data: eventHex(vals...)}
			base.Kind, base.Amount0, base.Amount1 = "INITIALIZE", "0", "0"
			base.Initialization = &domain.ConcentratedSwapState{SqrtPriceX96: domain.Amount(price.String()), Tick: tick, Liquidity: "0"}
			return log, base
		},
		decode: func(l Log) (any, error) {
			facts := domain.FactBlock{}
			err := decodeSingletonHistory(context.Background(), &facts, []Receipt{{TxHash: "0x" + strings.Repeat("cd", 32), Logs: []Log{l}}}, []config.PoolConfig{pool}, func() uint8 {
				if kind == "position" {
					return 2
				}
				if infinity {
					return 2
				}
				return 1
			}(), infinity)
			if err != nil {
				return nil, err
			}
			if len(l.Topics) == 0 {
				return nil, fmt.Errorf("SKIPPED")
			}
			if kind == "swap" && len(facts.Swaps) == 0 || kind != "swap" && len(facts.Liquidity) == 0 {
				panic("known event silently skipped")
			}
			if kind == "swap" {
				return facts.Swaps[0], nil
			}
			return facts.Liquidity[0], nil
		},
	}
}

func clEventBoolInt(v bool) int {
	if v {
		return 1
	}
	return 0
}

func clEventSignedAmount(i int, negative bool) *big.Int {
	var n *big.Int
	switch i % 7 {
	case 0:
		n = big.NewInt(0)
	case 1:
		n = big.NewInt(1)
	case 2:
		n = new(big.Int).Lsh(big.NewInt(1), 64)
	case 3:
		n = new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 255), big.NewInt(1))
	case 4:
		n = new(big.Int).Lsh(big.NewInt(1), 255) // int256 minimum when negative
		if !negative {
			n.Sub(n, big.NewInt(1))
		}
	case 5:
		n = new(big.Int).Lsh(big.NewInt(1), 127)
	default:
		n = new(big.Int).Rand(rand.New(rand.NewSource(int64(i)+0x51)), new(big.Int).Lsh(big.NewInt(1), 255))
	}
	if negative && n.Sign() != 0 {
		n.Neg(n)
	}
	return n
}

func clEventSwapAmountsWant(a, b *big.Int) [4]domain.Amount {
	out := [4]domain.Amount{"0", "0", "0", "0"}
	if a.Sign() < 0 {
		out[2] = domain.Amount(new(big.Int).Abs(a).String())
	} else {
		out[0] = domain.Amount(a.String())
	}
	if b.Sign() < 0 {
		out[3] = domain.Amount(new(big.Int).Abs(b).String())
	} else {
		out[1] = domain.Amount(b.String())
	}
	return out
}

func clEventSwapAmountsSpec(pancake bool) eventSpec {
	name, topic, words := "clEventDecodeSwapAmountsV3", v3SwapTopic, 5
	if pancake {
		name, topic, words = "clEventDecodeSwapAmountsPancakeV3", pancakeV3SwapTopic, 7
	}
	fields := []eventField{
		{name: "amount0", topic: -1, word: 0, bits: 256, signed: true},
		{name: "amount1", topic: -1, word: 1, bits: 256, signed: true},
		{name: "price", topic: -1, word: 2, bits: 160},
		{name: "liquidity", topic: -1, word: 3, bits: 128},
		{name: "tick", topic: -1, word: 4, bits: 24, signed: true},
	}
	if pancake {
		fields = append(fields,
			eventField{name: "protocol-fee0", topic: -1, word: 5, bits: 128},
			eventField{name: "protocol-fee1", topic: -1, word: 6, bits: 128})
	}
	return eventSpec{
		name: name, topics: 1, words: words, fields: fields,
		build: func(r *rand.Rand, i int) (Log, any) {
			// Keep the two signed deltas in opposite directions.  The explicit
			// minimum value covers the int256 edge without relying on production
			// conversion helpers.
			a := clEventSignedAmount(i, i%3 == 1)
			b := clEventSignedAmount(i+3, i%3 != 1)
			if i%11 == 0 {
				a, b = big.NewInt(0), big.NewInt(0)
			} else if a.Sign() != 0 && b.Sign() != 0 && a.Sign() == b.Sign() {
				b.Neg(b)
			}
			if i >= 12 {
				a = new(big.Int).Rand(r, new(big.Int).Lsh(big.NewInt(1), 254))
				a.Add(a, big.NewInt(1))
				b = new(big.Int).Rand(r, new(big.Int).Lsh(big.NewInt(1), 254))
				b.Add(b, big.NewInt(1))
				if i&1 == 0 {
					a.Neg(a)
				}
				if i&1 == 0 { /* opposite signs */
				} else {
					b.Neg(b)
				}
			}
			price := new(big.Int).Rand(r, new(big.Int).Lsh(big.NewInt(1), 160))
			liq := new(big.Int).Rand(r, new(big.Int).Lsh(big.NewInt(1), 128))
			tick := big.NewInt(int64((i % 1774543) - 887271))
			switch i % 6 {
			case 0:
				price.SetInt64(1)
				liq.SetInt64(0)
				tick.SetInt64(-1 << 23)
			case 1:
				price.Sub(new(big.Int).Lsh(big.NewInt(1), 160), big.NewInt(1))
				liq.Sub(new(big.Int).Lsh(big.NewInt(1), 128), big.NewInt(1))
				tick.SetInt64(1<<23 - 1)
			case 2:
				tick.SetInt64(0)
			case 3:
				tick.SetInt64(-1)
			case 4:
				tick.SetInt64(1)
			}
			data := []*big.Int{a, b, price, liq, tick}
			if pancake {
				// Protocol fees must be no larger than an input and must be zero
				// for an output.  A one-unit fee on each input exercises the
				// non-zero path without making the base sample invalid.
				fee0, fee1 := big.NewInt(0), big.NewInt(0)
				maxFee := new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 128), big.NewInt(1))
				if a.Sign() > 0 {
					fee0.Set(maxFee)
					if fee0.Cmp(a) > 0 {
						fee0.Set(a)
					}
				}
				if b.Sign() > 0 {
					fee1.Set(maxFee)
					if fee1.Cmp(b) > 0 {
						fee1.Set(b)
					}
				}
				data = append(data, fee0, fee1)
			}
			encoded := make([][]byte, len(data))
			for j, v := range data {
				encoded[j] = clEventWordInt(v)
			}
			return Log{Topics: []string{topic}, Data: eventHex(encoded...)}, clEventSwapAmountsWant(a, b)
		},
		decode: func(l Log) (any, error) {
			b, err := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
			if err != nil {
				return nil, err
			}
			return decodeSwapAmounts(b, topic)
		},
		tolerated: map[string]string{
			"topics-empty": "decodeSwapFactsContext facts.go:517",
			"topics-short": "decodeSwapFactsContext facts.go:520",
			"topics-long":  "decodeSwapFactsContext facts.go:520",
		},
		semantic: map[string]func(*rand.Rand, *Log){
			"same-sign": func(_ *rand.Rand, l *Log) {
				b, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
				for i := 0; i < 32; i++ {
					b[i], b[32+i] = 0, 0
				}
				b[31], b[63] = 1, 1
				l.Data = eventHex(b)
			},
		},
	}
}

func clEventLiquiditySpec(mint bool) eventSpec {
	name := "clEventDecodeV3LiquidityWordsBurn"
	words := 3
	if mint {
		name, words = "clEventDecodeV3LiquidityWordsMint", 4
	}
	fields := []eventField{
		{name: "owner", topic: 1, bits: 160},
		{name: "lower", topic: 2, bits: 24, signed: true},
		{name: "upper", topic: 3, bits: 24, signed: true},
	}
	if mint {
		fields = append(fields, eventField{name: "sender", topic: -1, word: 0, bits: 256})
		fields = append(fields, eventField{name: "liquidity", topic: -1, word: 1, bits: 128})
		fields = append(fields, eventField{name: "amount0", topic: -1, word: 2, bits: 256}, eventField{name: "amount1", topic: -1, word: 3, bits: 256})
	} else {
		fields = append(fields, eventField{name: "liquidity", topic: -1, word: 0, bits: 128})
		fields = append(fields, eventField{name: "amount0", topic: -1, word: 1, bits: 256}, eventField{name: "amount1", topic: -1, word: 2, bits: 256})
	}
	return eventSpec{
		name: name, topics: 4, words: words, fields: fields,
		build: func(r *rand.Rand, i int) (Log, any) {
			lower := int32(-887200 + (i%1000)*60)
			upper := lower + 60
			if upper >= domain.MaxV3Tick {
				lower, upper = -60, 60
			}
			owner := clEventPaddedAddress(i + 1)
			topic := v3BurnTopic
			if mint {
				topic = v3MintTopic
			}
			topics := []string{topic, owner, eventHex(eventWord(big.NewInt(int64(lower)))), eventHex(eventWord(big.NewInt(int64(upper))))}
			liq := new(big.Int).Rand(r, new(big.Int).Lsh(big.NewInt(1), 128))
			a0 := new(big.Int).Rand(r, new(big.Int).Lsh(big.NewInt(1), 256))
			a1 := new(big.Int).Rand(r, new(big.Int).Lsh(big.NewInt(1), 256))
			data := [][]byte{eventWord(liq), eventWord(a0), eventWord(a1)}
			if mint {
				topics[0] = v3MintTopic
				data = [][]byte{eventWord(big.NewInt(0)), eventWord(liq), eventWord(a0), eventWord(a1)}
			}
			wantRaw := make([]byte, 0, words*32)
			for _, w := range data {
				wantRaw = append(wantRaw, w...)
			}
			return Log{Topics: topics, Data: eventHex(data...)}, struct {
				Bounds [2]int32
				Raw    []byte
				Amount *big.Int
			}{[2]int32{lower, upper}, wantRaw, liq}
		},
		decode: func(l Log) (any, error) {
			gotBounds, raw, amount, err := decodeV3LiquidityWords(l, mint)
			if err != nil {
				return nil, err
			}
			return struct {
				Bounds [2]int32
				Raw    []byte
				Amount *big.Int
			}{gotBounds, raw, amount}, nil
		},
		semantic: map[string]func(*rand.Rand, *Log){
			"reversed-range": func(_ *rand.Rand, l *Log) {
				l.Topics[2], l.Topics[3] = l.Topics[3], l.Topics[2]
			},
			"equal-range":        func(_ *rand.Rand, l *Log) { l.Topics[3] = l.Topics[2] },
			"lower-out-of-range": func(_ *rand.Rand, l *Log) { l.Topics[2] = eventHex(eventWord(big.NewInt(int64(domain.MinV3Tick - 1)))) },
			"upper-out-of-range": func(_ *rand.Rand, l *Log) { l.Topics[3] = eventHex(eventWord(big.NewInt(int64(domain.MaxV3Tick + 1)))) },
		},
		tolerated: map[string]string{
			"field-owner-next-bit": "replayV3ReceiptEvents in chain-parser-go/internal/chain/evm/v3.go:67-68",
			"field-owner-top-bit":  "replayV3ReceiptEvents in chain-parser-go/internal/chain/evm/v3.go:67-68",
		},
	}
}

func clEventReplayLiquidityOwnerSpec(mint bool) eventSpec {
	address := clEventHighAddress(0x3300)
	words := 3
	if mint {
		words = 4
	}
	fields := []eventField{{name: "owner", topic: 1, bits: 160}, {name: "lower", topic: 2, bits: 24, signed: true}, {name: "upper", topic: 3, bits: 24, signed: true}}
	liquidityWord := 0
	if mint {
		fields = append(fields, eventField{name: "sender", topic: -1, word: 0, bits: 256})
		liquidityWord = 1
	}
	fields = append(fields, eventField{name: "liquidity", topic: -1, word: liquidityWord, bits: 128}, eventField{name: "amount0", topic: -1, word: liquidityWord + 1, bits: 256}, eventField{name: "amount1", topic: -1, word: liquidityWord + 2, bits: 256})
	return eventSpec{
		name: fmt.Sprintf("clEventReplayV3LiquidityOwner_%v", mint), topics: 4, words: words, fields: fields,
		build: func(r *rand.Rand, i int) (Log, any) {
			liquidity := new(big.Int).Rand(r, new(big.Int).Lsh(big.NewInt(1), 128))
			if i%11 == 0 {
				liquidity.Sub(new(big.Int).Lsh(big.NewInt(1), 128), big.NewInt(1))
			}
			lower := int32(-60 * (1 + i%100))
			upper := lower + 60
			topic := v3BurnTopic
			data := [][]byte{eventWord(liquidity), eventWord(big.NewInt(0)), eventWord(big.NewInt(0))}
			if mint {
				topic = v3MintTopic
				data = [][]byte{eventWord(big.NewInt(0)), eventWord(liquidity), eventWord(big.NewInt(0)), eventWord(big.NewInt(0))}
			}
			log := Log{
				Address: address,
				Topics:  []string{topic, clEventPaddedAddress(i + 1), eventHex(eventWord(big.NewInt(int64(lower)))), eventHex(eventWord(big.NewInt(int64(upper))))},
				Data:    eventHex(data...),
			}
			return log, liquidity.String()
		},
		decode: func(l Log) (any, error) {
			if err := replayV3ReceiptEvents(context.Background(), clEventReplayStream([]Log{l}), map[string]*v3ReceiptReplay{address: {topic: v3SwapTopic, spacing: 60}}); err != nil {
				return nil, err
			}
			if len(l.Topics) == 0 {
				return nil, fmt.Errorf("CALLER_FILTER")
			}
			b, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
			return new(big.Int).SetBytes(b[liquidityWord*32 : (liquidityWord+1)*32]).String(), nil
		},
		semantic: func() map[string]func(*rand.Rand, *Log) {
			if !mint {
				return nil
			}
			return map[string]func(*rand.Rand, *Log){
				"sender-high-bit": func(_ *rand.Rand, l *Log) {
					b, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
					b[0] ^= 1
					l.Data = eventHex(b)
				},
				"sender-bit161": func(_ *rand.Rand, l *Log) {
					b, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
					b[11] ^= 1
					l.Data = eventHex(b)
				},
			}
		}(),
	}
}

func clEventSingletonAddressWord(i int) string {
	return clEventAddressWord(clEventHighAddress(i))
}

func clEventSingletonPool(infinity bool) config.PoolConfig {
	token0, token1 := clEventAddress(0x101), clEventAddress(0x202)
	params := "0x" + strings.Repeat("00", 32)
	manager := clEventHighAddress(0xaa)
	return config.PoolConfig{
		ID: manager + "/pool",
		Protocol: func() string {
			if infinity {
				return "pancake-infinity-cl"
			}
			return "uniswap-v4"
		}(),
		Token0: token0, Token1: token1,
		SingletonCL: &config.SingletonCLPoolConfig{Manager: manager, PoolID: "pool", LPFee: 3000, TickSpacing: 60, Parameters: params},
	}
}

func clEventSingletonSwapSpec(infinity bool) eventSpec {
	name, words := "clEventDecodeSingletonHistorySwapV4", 6
	if infinity {
		name, words = "clEventDecodeSingletonHistorySwapInfinity", 7
	}
	fields := []eventField{{name: "pool", topic: 1, bits: 256}, {name: "caller", topic: 2, bits: 160},
		{name: "delta0", topic: -1, word: 0, bits: 128, signed: true}, {name: "delta1", topic: -1, word: 1, bits: 128, signed: true},
		{name: "price", topic: -1, word: 2, bits: 160}, {name: "liquidity", topic: -1, word: 3, bits: 128},
		{name: "tick", topic: -1, word: 4, bits: 24, signed: true}, {name: "fee", topic: -1, word: 5, bits: 24}}
	if infinity {
		fields = append(fields, eventField{name: "protocol-fee", topic: -1, word: 6, bits: 16})
	}
	return eventSpec{
		name: name, topics: 3, words: words, fields: fields,
		build: func(r *rand.Rand, i int) (Log, any) {
			ticks := clEventTableTicks()
			tick := ticks[i%len(ticks)]
			price := clEventTickPrice(tick)
			liq := new(big.Int).Rand(r, new(big.Int).Lsh(big.NewInt(1), 128))
			var d0, d1 *big.Int
			switch i % 6 {
			case 0:
				d0, d1 = big.NewInt(-1), big.NewInt(1)
			case 1:
				d0, d1 = big.NewInt(1), big.NewInt(-1)
			case 2:
				d0, d1 = big.NewInt(0), new(big.Int).Neg(new(big.Int).Lsh(big.NewInt(1), 127))
			case 3:
				d0, d1 = new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 127), big.NewInt(1)), big.NewInt(-1)
			case 4:
				d0, d1 = new(big.Int).Neg(new(big.Int).Lsh(big.NewInt(1), 127)), new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 127), big.NewInt(1))
			default:
				d0 = new(big.Int).Rand(r, new(big.Int).Lsh(big.NewInt(1), 127))
				d0.Add(d0, big.NewInt(1))
				d1 = new(big.Int).Neg(new(big.Int).Rand(r, new(big.Int).Lsh(big.NewInt(1), 127)))
				if d1.Sign() == 0 {
					d1.SetInt64(-1)
				}
			}
			fee := new(big.Int).SetUint64(3000 + uint64(i%998))
			protocolFee := big.NewInt(0)
			if infinity {
				switch i % 8 {
				case 0:
					protocolFee.SetInt64(0)
				case 1:
					protocolFee.SetInt64(1)
				case 2:
					protocolFee.SetInt64(3999)
				case 3:
					protocolFee.SetInt64(4000)
				default:
					protocolFee.SetUint64(uint64(2 + r.Intn(3999)))
				}
				fee = new(big.Int).SetUint64(clEventCombinedFee(3000, protocolFee.Uint64()))
			}
			vals := [][]byte{eventWord(d0), eventWord(d1), eventWord(price), eventWord(liq), eventWord(big.NewInt(int64(tick))), eventWord(fee)}
			if infinity {
				vals = append(vals, eventWord(protocolFee))
			}
			return Log{Topics: []string{func() string {
					if infinity {
						return infinityCLHistorySwapTopic
					}
					return v4HistorySwapTopic
				}(), clEventSingletonAddressWord(i + 1), clEventSingletonAddressWord(i + 2)}, Data: eventHex(vals...)}, func() any {
					amounts := [4]domain.Amount{"0", "0", "0", "0"}
					for j, d := range []*big.Int{d0, d1} {
						if d.Sign() < 0 {
							amounts[j] = domain.Amount(new(big.Int).Neg(d).String())
						} else {
							amounts[j+2] = domain.Amount(d.String())
						}
					}
					state := &domain.ConcentratedSwapState{SqrtPriceX96: domain.Amount(price.String()), Tick: tick, Liquidity: domain.Amount(liq.String())}
					var inf *domain.InfinityCLHistoryFee
					if infinity {
						inf = &domain.InfinityCLHistoryFee{TotalPips: uint32(fee.Uint64()), ProtocolPips: uint32(protocolFee.Uint64())}
					}
					return struct {
						Amounts [4]domain.Amount
						State   *domain.ConcentratedSwapState
						Fee     *domain.InfinityCLHistoryFee
					}{amounts, state, inf}
				}()
		},
		decode: func(l Log) (any, error) {
			amounts, state, fee, err := decodeSingletonHistorySwap(l, 3000, infinity)
			if err != nil {
				return nil, err
			}
			return struct {
				Amounts [4]domain.Amount
				State   *domain.ConcentratedSwapState
				Fee     *domain.InfinityCLHistoryFee
			}{amounts, state, fee}, nil
		},
		semantic: func() map[string]func(*rand.Rand, *Log) {
			m := map[string]func(*rand.Rand, *Log){
				"same-direction": func(r *rand.Rand, l *Log) {
					b, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
					positive := new(big.Int).Rand(r, new(big.Int).Lsh(big.NewInt(1), 127))
					positive.Add(positive, big.NewInt(1))
					copy(b[:32], eventWord(positive))
					copy(b[32:64], eventWord(positive))
					l.Data = eventHex(b)
				},
				"positive-zero": func(r *rand.Rand, l *Log) {
					b, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
					positive := new(big.Int).Rand(r, new(big.Int).Lsh(big.NewInt(1), 127))
					positive.Add(positive, big.NewInt(1))
					copy(b[:32], eventWord(positive))
					copy(b[32:64], eventWord(big.NewInt(0)))
					l.Data = eventHex(b)
				},
				"zero-positive": func(r *rand.Rand, l *Log) {
					b, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
					positive := new(big.Int).Rand(r, new(big.Int).Lsh(big.NewInt(1), 127))
					positive.Add(positive, big.NewInt(1))
					copy(b[:32], eventWord(big.NewInt(0)))
					copy(b[32:64], eventWord(positive))
					l.Data = eventHex(b)
				},
				"both-negative": func(r *rand.Rand, l *Log) {
					b, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
					negative := new(big.Int).Neg(new(big.Int).Rand(r, new(big.Int).Lsh(big.NewInt(1), 127)))
					if r.Intn(2) == 0 {
						negative = new(big.Int).Neg(new(big.Int).Lsh(big.NewInt(1), 127))
					}
					other := new(big.Int).Neg(new(big.Int).Rand(r, new(big.Int).Lsh(big.NewInt(1), 127)))
					if other.Sign() == 0 {
						other.SetInt64(-1)
					}
					copy(b[:32], eventWord(negative))
					copy(b[32:64], eventWord(other))
					l.Data = eventHex(b)
				},
				"fee-low": func(_ *rand.Rand, l *Log) {
					b, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
					copy(b[5*32:6*32], eventWord(big.NewInt(2999)))
					l.Data = eventHex(b)
				},
				"fee-high": func(_ *rand.Rand, l *Log) {
					b, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
					copy(b[5*32:6*32], eventWord(big.NewInt(4001)))
					l.Data = eventHex(b)
				},
			}
			if infinity {
				m["protocol-fee-over-cap"] = func(r *rand.Rand, l *Log) {
					b, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
					protocol := uint64(4001 + r.Intn(65535-4001+1))
					copy(b[6*32:7*32], eventWord(new(big.Int).SetUint64(protocol)))
					copy(b[5*32:6*32], eventWord(new(big.Int).SetUint64(clEventCombinedFee(3000, protocol))))
					l.Data = eventHex(b)
				}
			}
			return m
		}(),
	}
}

func clEventSingletonPositionSpec() eventSpec {
	return eventSpec{
		name: "clEventDecodeSingletonHistoryPosition", topics: 3, words: 4,
		fields: []eventField{{name: "pool", topic: 1, bits: 256}, {name: "owner", topic: 2, bits: 160}, {name: "lower", topic: -1, word: 0, bits: 24, signed: true}, {name: "upper", topic: -1, word: 1, bits: 24, signed: true}, {name: "delta", topic: -1, word: 2, bits: 128, signed: true}, {name: "salt", topic: -1, word: 3, bits: 256}},
		build: func(r *rand.Rand, i int) (Log, any) {
			lower, upper := int32(-600), int32(600)
			if i%2 == 0 {
				lower, upper = int32(-1200), int32(60)
			}
			delta := new(big.Int)
			switch i % 5 {
			case 0:
				delta.SetInt64(1)
			case 1:
				delta.Neg(new(big.Int).Lsh(big.NewInt(1), 127))
			case 2:
				delta.Sub(new(big.Int).Lsh(big.NewInt(1), 127), big.NewInt(1))
			case 3:
				delta.SetInt64(-1)
			default:
				delta.SetInt64(int64(i + 1))
			}
			salt := new(big.Int).Rand(r, new(big.Int).Lsh(big.NewInt(1), 256))
			log := Log{Topics: []string{v4HistoryModifyLiquidityTopic, clEventSingletonAddressWord(i + 1), clEventSingletonAddressWord(i + 2)}, Data: eventHex(eventWord(big.NewInt(int64(lower))), eventWord(big.NewInt(int64(upper))), eventWord(delta), eventWord(salt))}
			want := &domain.SingletonPositionChange{Owner: "0x" + strings.ToLower(strings.TrimPrefix(log.Topics[2], "0x")[24:]), Salt: eventHex(eventWord(salt)), TickLower: lower, TickUpper: upper, LiquidityDelta: delta.String()}
			return log, want
		},
		decode: func(l Log) (any, error) {
			return decodeSingletonHistoryPosition(l, 60)
		},
		semantic: map[string]func(*rand.Rand, *Log){
			"equal-ticks": func(_ *rand.Rand, l *Log) {
				b, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
				copy(b[32:64], b[:32])
				l.Data = eventHex(b)
			},
			"misaligned-tick": func(_ *rand.Rand, l *Log) {
				b, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
				b[63]++
				l.Data = eventHex(b)
			},
			"reversed-ticks": func(_ *rand.Rand, l *Log) {
				b, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
				copy(b[32:64], b[:32])
				b[63]--
				l.Data = eventHex(b)
			},
			"out-of-range": func(_ *rand.Rand, l *Log) {
				b, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
				copy(b[:32], eventWord(big.NewInt(int64(domain.MinV3Tick-1))))
				l.Data = eventHex(b)
			},
			"lower-misaligned": func(_ *rand.Rand, l *Log) {
				b, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
				lower := new(big.Int).SetBytes(b[:32])
				lower.Sub(lower, big.NewInt(1))
				copy(b[:32], eventWord(lower))
				l.Data = eventHex(b)
			},
			"upper-misaligned": func(_ *rand.Rand, l *Log) {
				b, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
				upper := new(big.Int).SetBytes(b[32:64])
				upper.Add(upper, big.NewInt(1))
				copy(b[32:64], eventWord(upper))
				l.Data = eventHex(b)
			},
		},
	}
}

func clEventSingletonInitializeSpec(infinity bool) eventSpec {
	name := "clEventDecodeSingletonHistoryInitializeV4"
	if infinity {
		name = "clEventDecodeSingletonHistoryInitializeInfinity"
	}
	return eventSpec{
		name: name, topics: 4, words: 5,
		fields: []eventField{{name: "pool", topic: 1, bits: 256}, {name: "token0", topic: 2, bits: 160}, {name: "token1", topic: 3, bits: 160}, {name: "word0", topic: -1, word: 0, bits: 160}, {name: "word1", topic: -1, word: 1, bits: 24, signed: true}, {name: "word2", topic: -1, word: 2, bits: 256}, {name: "price", topic: -1, word: 3, bits: 160}, {name: "tick", topic: -1, word: 4, bits: 24, signed: true}},
		build: func(_ *rand.Rand, i int) (Log, any) {
			pool := clEventSingletonPool(infinity)
			ticks := clEventTableTicks()
			tick := ticks[i%len(ticks)]
			price := clEventTickPrice(tick)
			zero := eventWord(big.NewInt(0))
			fee := eventWord(big.NewInt(3000))
			spacing := eventWord(big.NewInt(60))
			params, _ := hex.DecodeString(strings.TrimPrefix(pool.SingletonCL.Parameters, "0x"))
			vals := [][]byte{fee, spacing, zero, eventWord(price), eventWord(big.NewInt(int64(tick)))}
			if infinity {
				vals = [][]byte{zero, fee, params, eventWord(price), eventWord(big.NewInt(int64(tick)))}
			}
			log := Log{Topics: []string{func() string {
				if infinity {
					return infinityCLHistoryInitializeTopic
				}
				return v4HistoryInitializeTopic
			}(), clEventSingletonAddressWord(i + 1), clEventPaddedAddress(0x101), clEventPaddedAddress(0x202)}, Data: eventHex(vals...)}
			return log, &domain.ConcentratedSwapState{SqrtPriceX96: domain.Amount(price.String()), Tick: tick, Liquidity: "0"}
		},
		decode: func(l Log) (any, error) {
			return decodeSingletonHistoryInitialize(l, clEventSingletonPool(infinity), infinity)
		},
	}
}

func clEventNativeSpec(kind string) eventSpec {
	name, topic, words, topicCount, scopeOracle, scopePancake := "clEventNativeV3Receipt_"+kind, "", 0, 1, false, true
	switch kind {
	case "grow":
		topic, words, scopeOracle, scopePancake = v3OracleGrowTopic, 2, true, false
	case "swap":
		topic, words, topicCount = pancakeV3SwapTopic, 7, 3
	case "flash":
		topic, words, topicCount = v3FlashTopic, 4, 3
	case "collect":
		topic, words, topicCount = v3CollectFeeTopic, 2, 3
	case "rate":
		topic, words = v3SetFeeTopic, 4
	}
	fields := make([]eventField, words)
	for i := range fields {
		bits := 256
		if kind == "grow" || kind == "rate" {
			bits = 16
		}
		if kind == "collect" {
			bits = 128
		}
		if kind == "swap" && i >= 5 {
			bits = 128
		}
		fields[i] = eventField{name: "word" + string(rune('0'+i)), topic: -1, word: i, bits: bits}
	}
	for i := 1; i < topicCount; i++ {
		fields = append(fields, eventField{name: "topic" + string(rune('0'+i)), topic: i, bits: 160})
	}
	semantic := map[string]func(*rand.Rand, *Log){
		"removed":            func(_ *rand.Rand, l *Log) { l.Removed = true },
		"index-noncanonical": func(_ *rand.Rand, l *Log) { l.Index = "0x01" },
	}
	if kind == "grow" {
		semantic["old-zero"] = func(_ *rand.Rand, l *Log) {
			b, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
			for i := range b[:32] {
				b[i] = 0
			}
			l.Data = eventHex(b)
		}
		semantic["new-not-greater"] = func(_ *rand.Rand, l *Log) {
			b, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
			copy(b[32:64], b[:32])
			l.Data = eventHex(b)
		}
	}
	if kind == "rate" {
		semantic["rate-low"] = func(_ *rand.Rand, l *Log) {
			b, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
			copy(b[:32], eventWord(big.NewInt(999)))
			l.Data = eventHex(b)
		}
		semantic["rate-high"] = func(_ *rand.Rand, l *Log) {
			b, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
			copy(b[:32], eventWord(big.NewInt(4001)))
			l.Data = eventHex(b)
		}
	}
	return eventSpec{
		name: name, topics: topicCount, words: words, fields: fields,
		build: func(r *rand.Rand, i int) (Log, any) {
			vals := make([][]byte, words)
			ev := domain.NativeV3ReceiptEvent{PoolID: clEventHighAddress(0x1111), LogIndex: uint64(i)}
			switch kind {
			case "grow":
				old, next := int64(i+1), int64(i+201)
				vals[0], vals[1] = eventWord(big.NewInt(old)), eventWord(big.NewInt(next))
				ev.Kind, ev.OldSetting, ev.NewSetting = kind, uint32(old), uint32(next)
			case "rate":
				for j := range vals {
					vals[j] = eventWord(big.NewInt(int64(1000 + (i+j)%3001)))
				}
				ev.Kind, ev.OldSetting, ev.NewSetting = kind, uint32(new(big.Int).SetBytes(append(vals[1], vals[0]...)).Uint64()), 0
				ev.OldSetting = uint32(1000+(i)%3001) | uint32(1000+(i+1)%3001)<<16
				ev.NewSetting = uint32(1000+(i+2)%3001) | uint32(1000+(i+3)%3001)<<16
			case "swap":
				amount0, amount1 := new(big.Int).SetUint64(uint64(i+1)), new(big.Int).Neg(new(big.Int).SetUint64(uint64(i+2)))
				if i%3 == 1 {
					amount0, amount1 = new(big.Int).Neg(new(big.Int).SetUint64(uint64(i+1))), new(big.Int).SetUint64(uint64(i+2))
				}
				fee0, fee1 := big.NewInt(0), big.NewInt(0)
				if i%4 == 2 {
					amount0 = new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 128), big.NewInt(1))
					amount1 = big.NewInt(-1)
					fee0.SetUint64(^uint64(0))
					fee0.SetBit(fee0, 64, 1)
					fee0.Sub(new(big.Int).Lsh(big.NewInt(1), 128), big.NewInt(1))
				}
				if i%4 == 3 {
					amount0 = big.NewInt(-1)
					amount1 = new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 128), big.NewInt(1))
					fee1.SetUint64(^uint64(0))
					fee1.SetBit(fee1, 64, 1)
					fee1.Sub(new(big.Int).Lsh(big.NewInt(1), 128), big.NewInt(1))
				}
				if amount0.Sign() < 0 {
					fee0.SetInt64(0)
				}
				if amount1.Sign() < 0 {
					fee1.SetInt64(0)
				}
				vals = [][]byte{eventWord(amount0), eventWord(amount1), eventWord(big.NewInt(1)), eventWord(big.NewInt(1)), eventWord(big.NewInt(0)), eventWord(fee0), eventWord(fee1)}
				ev.Kind, ev.Amount0, ev.Amount1 = kind, domain.Amount(fee0.String()), domain.Amount(fee1.String())
			case "flash", "collect":
				for j := range vals {
					vals[j] = eventWord(new(big.Int).Rand(r, new(big.Int).Lsh(big.NewInt(1), 128)))
				}
				ev.Kind, ev.Amount0, ev.Amount1 = kind, domain.Amount(new(big.Int).SetBytes(vals[words-2]).String()), domain.Amount(new(big.Int).SetBytes(vals[words-1]).String())
			}
			topics := []string{topic}
			for j := 1; j < topicCount; j++ {
				topics = append(topics, clEventPaddedAddress(i+j+1000))
			}
			return Log{Topics: topics, Data: eventHex(vals...), Index: "0x" + new(big.Int).SetUint64(uint64(i)).Text(16)}, ev
		},
		decode: func(l Log) (any, error) {
			if len(l.Topics) == 0 {
				return nil, fmt.Errorf("CALLER_FILTER")
			}
			return decodeNativeV3ReceiptEvent(l, clEventHighAddress(0x1111), domain.NativeV3ReceiptScope{Oracle: scopeOracle, PancakeFees: scopePancake})
		},
		tolerated: func() map[string]string {
			out := map[string]string{}
			for i := 1; i < topicCount; i++ {
				out[fmt.Sprintf("field-topic%d-next-bit", i)] = "decodeNativeV3ReceiptEvent does not publish indexed address fields v3_storage_receipts.go:95-128"
				out[fmt.Sprintf("field-topic%d-top-bit", i)] = "decodeNativeV3ReceiptEvent does not publish indexed address fields v3_storage_receipts.go:95-128"
			}
			return out
		}(),
		semantic: semantic,
	}
}

func TestCLEventCorruptionDirectSpecs(t *testing.T) {
	seed := int64(0xC1E00001)
	for _, spec := range []eventSpec{clEventSwapAmountsSpec(false), clEventSwapAmountsSpec(true), clEventLiquiditySpec(false), clEventLiquiditySpec(true), clEventReplayLiquidityOwnerSpec(true), clEventReplayLiquidityOwnerSpec(false), clEventSwapEntrySpec("uniswap-v3", false), clEventSwapEntrySpec("uniswap-v3", true), clEventSwapEntrySpec("pancake-v3", false), clEventSwapEntrySpec("pancake-v3", true), clEventSwapEntrySpec("aerodrome-slipstream", false), clEventSwapEntrySpec("aerodrome-slipstream", true), clEventCLLiquidityEntrySpec("MINT"), clEventCLLiquidityEntrySpec("BURN"), clEventCLLiquidityEntrySpec("INITIALIZE"), clEventSingletonEntrySpec("swap", false), clEventSingletonEntrySpec("swap", true), clEventSingletonEntrySpec("position", false), clEventSingletonEntrySpec("position", true), clEventSingletonEntrySpec("initialize", false), clEventSingletonEntrySpec("initialize", true), clEventSingletonSwapSpec(false), clEventSingletonSwapSpec(true), clEventSingletonPositionSpec(), clEventSingletonInitializeSpec(false), clEventSingletonInitializeSpec(true), clEventNativeSpec("grow"), clEventNativeSpec("swap"), clEventNativeSpec("flash"), clEventNativeSpec("collect"), clEventNativeSpec("rate")} {
		runEventSpec(t, spec, seed)
		seed++
	}
}

func TestCLEventSingletonPositionSpacingBoundaries(t *testing.T) {
	for _, spacing := range []int32{10, 60, 200} {
		t.Run(fmt.Sprintf("spacing-%d", spacing), func(t *testing.T) {
			r := rand.New(rand.NewSource(int64(0xC1E90000) + int64(spacing)))
			for i := 0; i < 120; i++ {
				lower := -spacing * int32(1+r.Intn(100))
				upper := lower + 2*spacing
				delta := new(big.Int).Rand(r, new(big.Int).Lsh(big.NewInt(1), 127))
				if delta.Sign() == 0 {
					delta.SetInt64(1)
				}
				base := Log{Topics: []string{v4HistoryModifyLiquidityTopic, clEventSingletonAddressWord(i + 1), clEventSingletonAddressWord(i + 2)}, Data: eventHex(eventWord(big.NewInt(int64(lower))), eventWord(big.NewInt(int64(upper))), eventWord(delta), eventWord(big.NewInt(int64(i))))}
				if _, err := decodeSingletonHistoryPosition(base, spacing); err != nil {
					t.Fatalf("legal spacing sample %d rejected: %v", i, err)
				}
				for name, mutate := range map[string]func(*Log){
					"lower-misaligned": func(l *Log) {
						b, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
						copy(b[:32], eventWord(big.NewInt(int64(lower+1))))
						l.Data = eventHex(b)
					},
					"upper-misaligned": func(l *Log) {
						b, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
						copy(b[32:64], eventWord(big.NewInt(int64(upper+1))))
						l.Data = eventHex(b)
					},
				} {
					bad := base
					mutate(&bad)
					if _, err := decodeSingletonHistoryPosition(bad, spacing); err == nil || err.Error() != "SINGLETON_HISTORY_POSITION_ABI" {
						t.Fatalf("%s spacing=%d sample=%d err=%v", name, spacing, i, err)
					}
				}
			}
		})
	}
}

func TestCLEventSingletonTransitionRejectsOneFieldStateDrift(t *testing.T) {
	// This path is tested separately from the ABI harness because it consumes
	// fact streams rather than one log.  Every mutation changes one state field.
	base := domain.FactBlock{Swaps: []domain.SwapFact{{PoolID: clEventHighAddress(0x1112) + "/0x" + strings.Repeat("22", 32), LogIndex: 1, Amount0In: "1", Amount1In: "1", Concentrated: &domain.ConcentratedSwapState{SqrtPriceX96: "1", Tick: 0, Liquidity: "1"}}}}
	if err := domain.VerifySingletonFactTransitions(context.Background(), []domain.FactBlock{base}, nil); err == nil {
		t.Fatal("unanchored singleton state was accepted")
	}
}

func clEventReplayLog(address, topic string, dataWords ...[]byte) Log {
	log := Log{Address: address, Topics: []string{topic}, Data: eventHex(dataWords...)}
	if topic != v3InitializeTopic {
		log.Topics = []string{topic, clEventPaddedAddress(0x10), clEventPaddedAddress(0x20)}
	}
	return log
}

func clEventReplayStream(logs []Log) iter.Seq2[uint64, Log] {
	return func(yield func(uint64, Log) bool) {
		for i, log := range logs {
			if !yield(uint64(i), log) {
				return
			}
		}
	}
}

type clEventReplayExpected struct {
	price     *big.Int
	tick      int32
	liquidity *big.Int
}

func clEventReplaySequence(r *rand.Rand, sequence int) ([]Log, clEventReplayExpected) {
	address := clEventHighAddress(0x3300 + sequence)
	initTicks := []int32{-60, 0, 60}
	initTick := initTicks[sequence%len(initTicks)]
	logs := []Log{clEventReplayLog(address, v3InitializeTopic, eventWord(clEventTickPrice(initTick)), eventWord(big.NewInt(int64(initTick))))}
	state := clEventReplayExpected{price: clEventTickPrice(initTick), tick: initTick, liquidity: big.NewInt(0)}
	owner := clEventPaddedAddress(0x5000 + sequence)
	for step := 0; step < 12+sequence%25; step++ {
		switch step % 6 {
		case 0:
			// A mint and a burn at the current tick exercise the active range.
			amount := new(big.Int).SetUint64(uint64(1 + r.Intn(1000)))
			lower, upper := state.tick-60, state.tick+60
			logs = append(logs, Log{Address: address, Topics: []string{v3MintTopic, owner, eventHex(eventWord(big.NewInt(int64(lower)))), eventHex(eventWord(big.NewInt(int64(upper))))}, Data: eventHex(eventWord(big.NewInt(0)), eventWord(amount), eventWord(big.NewInt(0)), eventWord(big.NewInt(0)))})
			if lower <= state.tick && state.tick < upper {
				state.liquidity.Add(state.liquidity, amount)
			}
		case 1:
			if state.liquidity.Sign() > 0 {
				amount := big.NewInt(1)
				logs = append(logs, Log{Address: address, Topics: []string{v3BurnTopic, owner, eventHex(eventWord(big.NewInt(int64(state.tick - 60)))), eventHex(eventWord(big.NewInt(int64(state.tick + 60))))}, Data: eventHex(eventWord(amount), eventWord(big.NewInt(0)), eventWord(big.NewInt(0)))})
				state.liquidity.Sub(state.liquidity, amount)
			}
		case 2, 4:
			// Cross a bucket in both directions.  The independent state machine
			// uses only the table values above and the same active-range rule.
			newTick := state.tick + 60
			if newTick > 60 {
				newTick = -60
			}
			amount0, amount1 := big.NewInt(0), new(big.Int).SetUint64(uint64(1+r.Intn(1000)))
			if newTick < state.tick {
				amount0, amount1 = new(big.Int).SetUint64(uint64(1+r.Intn(1000))), big.NewInt(0)
			}
			newLiquidity := new(big.Int).SetUint64(uint64(r.Int63n(1 << 20)))
			logs = append(logs, clEventReplayLog(address, v3SwapTopic, eventWord(amount0), eventWord(amount1), eventWord(clEventTickPrice(newTick)), eventWord(newLiquidity), eventWord(big.NewInt(int64(newTick)))))
			state.tick, state.price, state.liquidity = newTick, clEventTickPrice(newTick), newLiquidity
		case 3:
			// Same-bucket swap keeps the active liquidity unchanged.
			logs = append(logs, clEventReplayLog(address, v3SwapTopic, eventWord(big.NewInt(0)), eventWord(big.NewInt(0)), eventWord(state.price), eventWord(state.liquidity), eventWord(big.NewInt(int64(state.tick)))))
		case 5:
			amount := new(big.Int).SetUint64(uint64(1 + r.Intn(1000)))
			lower, upper := state.tick-60, state.tick+60
			logs = append(logs, Log{Address: address, Topics: []string{v3MintTopic, owner, eventHex(eventWord(big.NewInt(int64(lower)))), eventHex(eventWord(big.NewInt(int64(upper))))}, Data: eventHex(eventWord(big.NewInt(0)), eventWord(amount), eventWord(big.NewInt(0)), eventWord(big.NewInt(0)))})
			if lower <= state.tick && state.tick < upper {
				state.liquidity.Add(state.liquidity, amount)
			}
		}
	}
	return logs, state
}

func TestCLEventReplayV3RandomStateMachine(t *testing.T) {
	seen := map[string]bool{}
	var first []Log
	var firstAddress string
	for sequence := 0; sequence < 150; sequence++ {
		logs, want := clEventReplaySequence(rand.New(rand.NewSource(int64(0xC1E70000+sequence))), sequence)
		key := ""
		for _, log := range logs {
			key += strings.Join(log.Topics, "|") + log.Data
		}
		if seen[key] {
			t.Fatalf("duplicate replay sequence %d", sequence)
		}
		seen[key] = true
		address := logs[0].Address
		if first == nil {
			first, firstAddress = logs, address
		}
		scope := map[string]*v3ReceiptReplay{address: {topic: v3SwapTopic, spacing: 60}}
		if err := replayV3ReceiptEvents(context.Background(), clEventReplayStream(logs), scope); err != nil {
			t.Fatalf("sequence %d rejected: %v", sequence, err)
		}
		got := scope[address]
		if got.price.Cmp(want.price) != 0 || got.tick != want.tick || got.liquidity.Cmp(want.liquidity) != 0 {
			t.Fatalf("sequence %d state mismatch got price=%s tick=%d liquidity=%s want price=%s tick=%d liquidity=%s", sequence, got.price, got.tick, got.liquidity, want.price, want.tick, want.liquidity)
		}
	}
	if len(seen) != 150 {
		t.Fatalf("distinct replay sequences=%d", len(seen))
	}
	corruptionCounts := map[string]int{}
	for sequence := 0; sequence < 150; sequence++ {
		logs, _ := clEventReplaySequence(rand.New(rand.NewSource(int64(0xC1E70000+sequence))), sequence)
		address := logs[0].Address
		mutations := map[string]func([]Log){
			"duplicate-initialize":    func(bad []Log) { bad[1] = bad[0] },
			"initialize-before-event": func(bad []Log) { bad[0], bad[1] = bad[1], bad[0] },
			"equal-range": func(bad []Log) {
				for i := range bad {
					if bad[i].Topics[0] == v3MintTopic {
						bad[i].Topics[3] = bad[i].Topics[2]
						return
					}
				}
			},
			"tick-spacing": func(bad []Log) {
				for i := range bad {
					if bad[i].Topics[0] == v3MintTopic {
						bad[i].Topics[2] = eventHex(eventWord(big.NewInt(-59)))
						return
					}
				}
			},
			"owner-address-high-bit": func(bad []Log) {
				for i := range bad {
					if bad[i].Topics[0] == v3MintTopic {
						b, _ := hex.DecodeString(bad[i].Topics[1][2:])
						b[0] = 1
						bad[i].Topics[1] = eventHex(b)
						return
					}
				}
			},
			"mint-sender-high-bit": func(bad []Log) {
				for i := range bad {
					if bad[i].Topics[0] == v3MintTopic {
						b, _ := hex.DecodeString(bad[i].Data[2:])
						b[0] ^= 1
						bad[i].Data = eventHex(b)
						return
					}
				}
			},
			"mint-sender-bit161": func(bad []Log) {
				for i := range bad {
					if bad[i].Topics[0] == v3MintTopic {
						b, _ := hex.DecodeString(bad[i].Data[2:])
						b[11] ^= 1
						bad[i].Data = eventHex(b)
						return
					}
				}
			},
			"burn-underflow": func(bad []Log) {
				for i := range bad {
					if bad[i].Topics[0] == v3BurnTopic {
						b, _ := hex.DecodeString(bad[i].Data[2:])
						copy(b[:32], eventWord(new(big.Int).Lsh(big.NewInt(1), 128)))
						bad[i].Data = eventHex(b)
						return
					}
				}
			},
		}
		for name, mutate := range mutations {
			bad := make([]Log, len(logs))
			for i := range logs {
				bad[i] = logs[i]
				bad[i].Topics = append([]string(nil), logs[i].Topics...)
			}
			mutate(bad)
			if err := replayV3ReceiptEvents(context.Background(), clEventReplayStream(bad), map[string]*v3ReceiptReplay{address: {topic: v3SwapTopic, spacing: 60}}); err == nil {
				t.Fatalf("sequence %d corruption %s accepted", sequence, name)
			}
			corruptionCounts[name]++
		}
	}
	for name, count := range corruptionCounts {
		if count != 150 {
			t.Fatalf("replay corruption %s count=%d", name, count)
		}
	}
	t.Logf("replay legal=150 corruption-counts=%v", corruptionCounts)

	mutateAndReject := func(name string, mutate func([]Log)) {
		t.Run(name, func(t *testing.T) {
			bad := make([]Log, len(first))
			copy(bad, first)
			for i := range bad {
				bad[i].Topics = append([]string(nil), bad[i].Topics...)
			}
			mutate(bad)
			defer func() {
				if p := recover(); p != nil {
					t.Fatalf("panic: %v", p)
				}
			}()
			if err := replayV3ReceiptEvents(context.Background(), clEventReplayStream(bad), map[string]*v3ReceiptReplay{firstAddress: {topic: v3SwapTopic, spacing: 60}}); err == nil {
				t.Fatal("corruption accepted")
			}
		})
	}
	mutateAndReject("duplicate-initialize", func(logs []Log) { logs[1] = logs[0] })
	mutateAndReject("initialize-before-event", func(logs []Log) { logs[0], logs[1] = logs[1], logs[0] })
	mutateAndReject("swap-liquidity-plus-one", func(logs []Log) {
		for i := range logs {
			if logs[i].Topics[0] == v3SwapTopic && len(logs[i].Data) == 322 {
				b, _ := hex.DecodeString(logs[i].Data[2:])
				v := new(big.Int).SetBytes(b[96:128])
				v.Add(v, big.NewInt(1))
				copy(b[96:128], eventWord(v))
				logs[i].Data = eventHex(b)
				return
			}
		}
	})
	mutateAndReject("swap-price-plus-one", func(logs []Log) {
		for i := range logs {
			if logs[i].Topics[0] == v3SwapTopic {
				b, _ := hex.DecodeString(logs[i].Data[2:])
				v := new(big.Int).Add(clEventTickPrice(1), big.NewInt(1))
				copy(b[64:96], eventWord(v))
				logs[i].Data = eventHex(b)
				return
			}
		}
	})
	mutateAndReject("swap-tick-plus-one", func(logs []Log) {
		for i := range logs {
			if logs[i].Topics[0] == v3SwapTopic {
				b, _ := hex.DecodeString(logs[i].Data[2:])
				copy(b[128:160], eventWord(big.NewInt(1)))
				logs[i].Data = eventHex(b)
				return
			}
		}
	})
	mutateAndReject("tick-spacing", func(logs []Log) {
		for i := range logs {
			if logs[i].Topics[0] == v3MintTopic {
				logs[i].Topics[2] = eventHex(eventWord(big.NewInt(-59)))
				return
			}
		}
	})
	mutateAndReject("equal-range", func(logs []Log) {
		for i := range logs {
			if logs[i].Topics[0] == v3MintTopic {
				logs[i].Topics[3] = logs[i].Topics[2]
				return
			}
		}
	})
	mutateAndReject("owner-address-high-bit", func(logs []Log) {
		for i := range logs {
			if logs[i].Topics[0] == v3MintTopic {
				b, _ := hex.DecodeString(logs[i].Topics[1][2:])
				b[0] = 1
				logs[i].Topics[1] = eventHex(b)
				return
			}
		}
	})
	mutateAndReject("burn-underflow", func(logs []Log) {
		for i := range logs {
			if logs[i].Topics[0] == v3BurnTopic {
				b, _ := hex.DecodeString(logs[i].Data[2:])
				copy(b[:32], eventWord(new(big.Int).Lsh(big.NewInt(1), 128)))
				logs[i].Data = eventHex(b)
				return
			}
		}
	})
}

func TestCLEventReplayV3OnePointCorruptions(t *testing.T) {
	address := clEventHighAddress(0x3301)
	price := clEventTickPrice(0)
	init := clEventReplayLog(address, v3InitializeTopic, eventWord(price), eventWord(big.NewInt(0)))
	swap := clEventReplayLog(address, v3SwapTopic, eventWord(big.NewInt(0)), eventWord(big.NewInt(0)), eventWord(price), eventWord(big.NewInt(0)), eventWord(big.NewInt(0)))
	valid := []Log{init, swap}
	newScope := func() map[string]*v3ReceiptReplay {
		return map[string]*v3ReceiptReplay{address: {topic: v3SwapTopic, spacing: 60}}
	}
	if err := replayV3ReceiptEvents(context.Background(), clEventReplayStream(valid), newScope()); err != nil {
		t.Fatalf("valid replay: %v", err)
	}
	cases := map[string]func([]Log) []Log{
		"duplicate-initialize": func(logs []Log) []Log { return []Log{logs[0], logs[0], logs[1]} },
		"liquidity-underflow": func(logs []Log) []Log {
			out := append([]Log(nil), logs...)
			out[1].Data = eventHex(eventWord(big.NewInt(-1)), eventWord(big.NewInt(0)), eventWord(price), eventWord(big.NewInt(0)), eventWord(big.NewInt(0)))
			return out
		},
		"price-width": func(logs []Log) []Log {
			out := append([]Log(nil), logs...)
			out[1].Data = eventHex(eventWord(big.NewInt(0)), eventWord(big.NewInt(0)), eventWord(new(big.Int).Lsh(big.NewInt(1), 160)), eventWord(big.NewInt(1)), eventWord(big.NewInt(0)))
			return out
		},
		"owner-address-width": func(logs []Log) []Log {
			out := append([]Log(nil), logs...)
			out[1].Topics = append([]string(nil), out[1].Topics...)
			b, _ := hex.DecodeString(strings.TrimPrefix(out[1].Topics[1], "0x"))
			b[0] = 1
			out[1].Topics[1] = eventHex(b)
			return out
		},
	}
	for name, mutate := range cases {
		t.Run(name, func(t *testing.T) {
			defer func() {
				if p := recover(); p != nil {
					t.Fatalf("panic: %v", p)
				}
			}()
			if err := replayV3ReceiptEvents(context.Background(), clEventReplayStream(mutate(valid)), newScope()); err == nil {
				t.Fatal("corruption accepted")
			}
		})
	}
	mint := Log{Address: address, Topics: []string{v3MintTopic, clEventPaddedAddress(1), eventHex(eventWord(big.NewInt(-60))), eventHex(eventWord(big.NewInt(60)))}, Data: eventHex(eventWord(big.NewInt(0)), eventWord(big.NewInt(1)), eventWord(big.NewInt(0)), eventWord(big.NewInt(0)))}
	burn := Log{Address: address, Topics: []string{v3BurnTopic, clEventPaddedAddress(1), eventHex(eventWord(big.NewInt(-60))), eventHex(eventWord(big.NewInt(60)))}, Data: eventHex(eventWord(big.NewInt(1)), eventWord(big.NewInt(0)), eventWord(big.NewInt(0)))}
	if err := replayV3ReceiptEvents(context.Background(), clEventReplayStream([]Log{init, mint, burn}), newScope()); err != nil {
		t.Fatalf("valid mint/burn replay: %v", err)
	}
	underflow := burn
	underflow.Data = eventHex(eventWord(big.NewInt(2)), eventWord(big.NewInt(0)), eventWord(big.NewInt(0)))
	if err := replayV3ReceiptEvents(context.Background(), clEventReplayStream([]Log{init, mint, underflow}), newScope()); err == nil {
		t.Fatal("liquidity underflow accepted")
	}
	max := new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 128), big.NewInt(1))
	overflowMint := mint
	overflowMint.Data = eventHex(eventWord(big.NewInt(0)), eventWord(max), eventWord(big.NewInt(0)), eventWord(big.NewInt(0)))
	plusOne := mint
	if err := replayV3ReceiptEvents(context.Background(), clEventReplayStream([]Log{init, overflowMint, plusOne}), newScope()); err == nil {
		t.Fatal("liquidity uint128 overflow accepted")
	}
}

func TestCLEventApplyPriceOnePointCorruptions(t *testing.T) {
	price := clEventTickPrice(0)
	init := Log{Topics: []string{v3InitializeTopic}, Data: eventHex(eventWord(price), eventWord(big.NewInt(0)))}
	base := &v3ReceiptReplay{topic: v3SwapTopic, spacing: 60}
	if err := base.applyPrice(init, v3InitializeTopic); err != nil {
		t.Fatalf("valid initialize: %v", err)
	}
	for name, mutate := range map[string]func(*Log){
		"data-short": func(l *Log) { l.Data = "0x00" },
		"price-width": func(l *Log) {
			l.Data = eventHex(eventWord(new(big.Int).Lsh(big.NewInt(1), 160)), eventWord(big.NewInt(0)))
		},
		"tick-width": func(l *Log) { l.Data = eventHex(eventWord(price), eventWord(big.NewInt(1<<23))) },
	} {
		t.Run(name, func(t *testing.T) {
			bad := init
			mutate(&bad)
			if err := (&v3ReceiptReplay{topic: v3SwapTopic, spacing: 60}).applyPrice(bad, v3InitializeTopic); err == nil {
				t.Fatal("applyPrice accepted corruption")
			}
		})
	}
	if err := base.applyPrice(init, v3InitializeTopic); err == nil {
		t.Fatal("duplicate initialize accepted")
	}
}

func TestCLEventReceiptLogIndexResponsibility(t *testing.T) {
	block := RawBlock{Hash: "0x" + strings.Repeat("aa", 32), Transactions: []string{"0x" + strings.Repeat("01", 32), "0x" + strings.Repeat("02", 32)}}
	makeReceipt := func(tx uint64, logIndex string) Receipt {
		txHash := block.Transactions[tx]
		return Receipt{BlockHash: block.Hash, TxHash: txHash, TxIndex: fmt.Sprintf("0x%x", tx), Logs: []Log{{BlockHash: block.Hash, TxHash: txHash, TxIndex: fmt.Sprintf("0x%x", tx), Index: logIndex, Address: clEventHighAddress(0x1101), Topics: []string{v3SwapTopic}, Data: "0x"}}}
	}
	valid := []Receipt{makeReceipt(0, "0x0"), makeReceipt(1, "0x1")}
	if err := ValidateReceipts(block, valid); err != nil {
		t.Fatalf("valid log order rejected: %v", err)
	}
	for name, mutate := range map[string]func([]Receipt){
		"descending":   func(rs []Receipt) { rs[0].Logs[0].Index, rs[1].Logs[0].Index = "0x1", "0x0" },
		"duplicate":    func(rs []Receipt) { rs[1].Logs[0].Index = "0x0" },
		"noncanonical": func(rs []Receipt) { rs[1].Logs[0].Index = "0x01" },
	} {
		t.Run(name, func(t *testing.T) {
			bad := append([]Receipt(nil), valid...)
			bad[0].Logs = append([]Log(nil), valid[0].Logs...)
			bad[1].Logs = append([]Log(nil), valid[1].Logs...)
			mutate(bad)
			if err := ValidateReceipts(block, bad); err == nil {
				t.Fatal("invalid log sequence accepted")
			}
		})
	}
}

func TestCLEventDecodeCLLiquidityAndSwapContext(t *testing.T) {
	block := domain.BlockRef{ChainKey: "evm:1", Number: 1, Hash: "0x" + strings.Repeat("aa", 32), ParentHash: "0x" + strings.Repeat("bb", 32), TimestampMS: 1}
	poolID := clEventHighAddress(0x4400)
	pool := config.PoolConfig{ID: poolID, Protocol: "uniswap-v3", Token0: clEventAddress(1), Token1: clEventAddress(2), V3: &config.V3PoolConfig{ExpectedFactory: clEventHighAddress(0x5500), ExpectedCodeSHA256: strings.Repeat("6", 64)}}
	price := clEventTickPrice(0)
	logs := make([]Log, 0, 150)
	for i := 0; i < 150; i++ {
		logs = append(logs, Log{Address: poolID, TxIndex: "0x0", Index: "0x" + new(big.Int).SetInt64(int64(i)).Text(16), Topics: []string{v3SwapTopic, clEventPaddedAddress(3), clEventPaddedAddress(4)}, Data: eventHex(eventWord(big.NewInt(1)), eventWord(big.NewInt(-1)), eventWord(price), eventWord(big.NewInt(1)), eventWord(big.NewInt(0)))})
	}
	receipts := []Receipt{{Logs: logs}}
	for _, clSwap := range []bool{false, true} {
		facts, err := decodeSwapFactsContext(context.Background(), block, receipts, []config.PoolConfig{pool}, domain.NativeUniswapV3SwapDecoder, clSwap)
		if err != nil || len(facts) != 150 {
			t.Fatalf("clSwap=%v facts=%d err=%v", clSwap, len(facts), err)
		}
	}
	mint := Log{Address: poolID, TxIndex: "0x0", Index: "0x0", Topics: []string{v3MintTopic, clEventPaddedAddress(5), eventHex(eventWord(big.NewInt(-60))), eventHex(eventWord(big.NewInt(60)))}, Data: eventHex(eventWord(big.NewInt(0)), eventWord(big.NewInt(1)), eventWord(big.NewInt(2)), eventWord(big.NewInt(3)))}
	init := Log{Address: poolID, TxIndex: "0x0", Index: "0x1", Topics: []string{v3InitializeTopic}, Data: eventHex(eventWord(price), eventWord(big.NewInt(0)))}
	for _, tc := range []struct{ positions, initialization bool }{{true, false}, {false, true}, {true, true}} {
		facts, err := decodeCLLiquidity(context.Background(), block, []Receipt{{TxHash: "0x" + strings.Repeat("12", 32), Logs: []Log{mint, init}}}, []config.PoolConfig{pool}, domain.NativeUniswapV3SwapDecoder, tc.positions, tc.initialization)
		if err != nil {
			t.Fatalf("positions=%v init=%v err=%v", tc.positions, tc.initialization, err)
		}
		want := 0
		if tc.positions {
			want++
		}
		if tc.initialization {
			want++
		}
		if len(facts) != want {
			t.Fatalf("positions=%v init=%v facts=%d want=%d", tc.positions, tc.initialization, len(facts), want)
		}
		for _, fact := range facts {
			if fact.PoolID != poolID || fact.Token0 != pool.Token0 || fact.Token1 != pool.Token1 || fact.TxIndex != 0 || fact.EventID != fmt.Sprintf("%s/%s/%d/%d", block.ChainKey, block.Hash, uint64(0), fact.LogIndex) {
				t.Fatalf("incomplete liquidity fact: %#v", fact)
			}
			if fact.Kind == "MINT" {
				if fact.LogIndex != 0 || fact.Amount0 != "2" || fact.Amount1 != "3" || fact.Concentrated == nil || fact.Concentrated.TickLower != -60 || fact.Concentrated.TickUpper != 60 || fact.Concentrated.Liquidity != "1" {
					t.Fatalf("wrong mint fact: %#v", fact)
				}
			} else if fact.Kind == "INITIALIZE" {
				if fact.LogIndex != 1 || fact.Amount0 != "0" || fact.Amount1 != "0" || fact.Initialization == nil || fact.Initialization.Tick != 0 || fact.Initialization.Liquidity != "0" || fact.Initialization.SqrtPriceX96 != domain.Amount(price.String()) {
					t.Fatalf("wrong initialize fact: %#v", fact)
				}
			} else {
				t.Fatalf("unexpected liquidity kind: %#v", fact)
			}
		}
	}
	for name, mutate := range map[string]func(*Log){
		"reversed":           func(l *Log) { l.Topics[2], l.Topics[3] = l.Topics[3], l.Topics[2] },
		"lower-out-of-range": func(l *Log) { l.Topics[2] = eventHex(eventWord(big.NewInt(int64(domain.MinV3Tick - 1)))) },
		"upper-out-of-range": func(l *Log) { l.Topics[3] = eventHex(eventWord(big.NewInt(int64(domain.MaxV3Tick + 1)))) },
	} {
		t.Run(name, func(t *testing.T) {
			bad := mint
			bad.Topics = append([]string(nil), mint.Topics...)
			mutate(&bad)
			if _, err := decodeCLLiquidity(context.Background(), block, []Receipt{{Logs: []Log{bad}}}, []config.PoolConfig{pool}, domain.NativeUniswapV3SwapDecoder, true, false); err == nil {
				t.Fatal("malformed liquidity range accepted")
			}
		})
	}
	zero := mint
	zero.Data = eventHex(eventWord(big.NewInt(0)), eventWord(big.NewInt(0)), eventWord(big.NewInt(0)), eventWord(big.NewInt(0)))
	if facts, err := decodeCLLiquidity(context.Background(), block, []Receipt{{Logs: []Log{zero}}}, []config.PoolConfig{pool}, domain.NativeUniswapV3SwapDecoder, true, false); err != nil || len(facts) != 1 || facts[0].Concentrated.Liquidity != "0" {
		t.Fatalf("zero liquidity should decode facts=%#v err=%v", facts, err)
	}
}

func TestCLEventCLLiquiditySpacingResponsibilityGap(t *testing.T) {
	block := domain.BlockRef{ChainKey: "evm:1", Number: 1, Hash: "0x" + strings.Repeat("aa", 32), ParentHash: "0x" + strings.Repeat("bb", 32), TimestampMS: 1}
	poolID := clEventHighAddress(0x4400)
	pool := config.PoolConfig{ID: poolID, Protocol: "uniswap-v3", Token0: clEventAddress(1), Token1: clEventAddress(2), V3: &config.V3PoolConfig{ExpectedFactory: clEventHighAddress(0x5500), ExpectedCodeSHA256: strings.Repeat("6", 64)}}
	badSpacing := Log{Address: poolID, TxIndex: "0x0", Index: "0x0", Topics: []string{v3MintTopic, clEventPaddedAddress(5), eventHex(eventWord(big.NewInt(-59))), eventHex(eventWord(big.NewInt(60)))}, Data: eventHex(eventWord(big.NewInt(0)), eventWord(big.NewInt(1)), eventWord(big.NewInt(0)), eventWord(big.NewInt(0)))}
	if got, err := decodeCLLiquidity(context.Background(), block, []Receipt{{Logs: []Log{badSpacing}}}, []config.PoolConfig{pool}, domain.NativeUniswapV3SwapDecoder, true, false); err != nil || len(got) != 1 {
		t.Fatalf("decodeCLLiquidity should defer spacing: %#v %v", got, err)
	}
	if err := replayV3ReceiptEvents(context.Background(), clEventReplayStream([]Log{badSpacing}), map[string]*v3ReceiptReplay{poolID: {topic: v3SwapTopic, spacing: 60}}); err == nil {
		t.Fatal("replay accepted tick spacing corruption")
	}
}

func TestCLEventNativeEmptyTopicCallerFilter(t *testing.T) {
	poolID := clEventHighAddress(0x7700)
	pools := []domain.Pool{{PoolID: poolID, Protocol: "uniswap-v3", ChainKey: "evm:1", V3: &domain.V3State{Oracle: &domain.V3OracleState{}}}}
	blocks := []domain.FactBlock{{}}
	receipts := [][]Receipt{{{Logs: []Log{{Address: poolID, Topics: nil, Data: "0x"}}}}}
	if err := attachNativeV3ReceiptWitness(context.Background(), blocks, receipts, pools); err != nil {
		t.Fatalf("empty topic was not caller-filtered: %v", err)
	}
	if blocks[0].NativeV3 == nil || len(blocks[0].NativeV3.Events) != 0 {
		t.Fatalf("empty topic produced native event: %#v", blocks[0].NativeV3)
	}
}

func TestCLEventVerifySingletonThreeFieldDrifts(t *testing.T) {
	poolID := clEventHighAddress(0x8800) + "/0x" + strings.Repeat("99", 32)
	price := clEventTickPrice(0)
	state := &domain.ConcentratedSwapState{SqrtPriceX96: domain.Amount(price.String()), Tick: 0, Liquidity: "0"}
	snapshot := &domain.SingletonCLState{Core: domain.ConcentratedState{SqrtPriceX96: domain.Amount(price.String()), Tick: 0, Liquidity: "0", TickSpacing: 60}}
	base := domain.FactBlock{Liquidity: []domain.LiquidityFact{{PoolID: poolID, LogIndex: 0, Initialization: state}}}
	if err := domain.VerifySingletonFactTransitions(context.Background(), []domain.FactBlock{base}, map[string]*domain.SingletonCLState{poolID: snapshot}); err != nil {
		t.Fatalf("valid singleton transition: %v", err)
	}
	mutations := map[string]func(*domain.ConcentratedSwapState){"price": func(s *domain.ConcentratedSwapState) {
		s.SqrtPriceX96 = domain.Amount(new(big.Int).Add(price, big.NewInt(1)).String())
	}, "tick": func(s *domain.ConcentratedSwapState) { s.Tick = 1 }, "liquidity": func(s *domain.ConcentratedSwapState) { s.Liquidity = "1" }}
	for name, mutate := range mutations {
		t.Run(name, func(t *testing.T) {
			got := *state
			mutate(&got)
			bad := domain.FactBlock{Liquidity: []domain.LiquidityFact{{PoolID: poolID, LogIndex: 0, Initialization: &got}}}
			if err := domain.VerifySingletonFactTransitions(context.Background(), []domain.FactBlock{bad}, map[string]*domain.SingletonCLState{poolID: snapshot}); err == nil {
				t.Fatal("state drift accepted")
			}
		})
	}
}

func clEventVerifySequence(sequence int) (domain.FactBlock, map[string]*domain.SingletonCLState) {
	poolID := clEventHighAddress(0x8800+sequence) + "/0x" + fmt.Sprintf("%064x", sequence+1)
	owner := clEventHighAddress(0x9900 + sequence)
	block := domain.FactBlock{}
	state := &domain.ConcentratedSwapState{SqrtPriceX96: domain.Amount(clEventTickPrice(0).String()), Tick: 0, Liquidity: "0"}
	balance := big.NewInt(0)
	logIndex := uint64(0)
	block.Liquidity = append(block.Liquidity, domain.LiquidityFact{PoolID: poolID, LogIndex: logIndex, Kind: "INITIALIZE", Amount0: "0", Amount1: "0", Initialization: &domain.ConcentratedSwapState{SqrtPriceX96: state.SqrtPriceX96, Tick: 0, Liquidity: "0"}})
	logIndex++
	for step := 0; step < 12+sequence%9; step++ {
		if step%3 != 2 {
			delta := big.NewInt(int64(1 + (sequence+step)%7))
			if step%3 == 1 && balance.Sign() > 0 {
				delta.Neg(delta)
				if new(big.Int).Abs(delta).Cmp(balance) > 0 {
					delta.Neg(delta)
				}
			}
			balance.Add(balance, delta)
			block.Liquidity = append(block.Liquidity, domain.LiquidityFact{PoolID: poolID, LogIndex: logIndex, Kind: "MODIFY_LIQUIDITY", V4Position: &domain.SingletonPositionChange{Owner: owner, Salt: fmt.Sprintf("0x%064x", sequence+7), TickLower: -60, TickUpper: 120, LiquidityDelta: delta.String()}})
			state.Liquidity = domain.Amount(balance.String())
			logIndex++
		}
		tick := int32(0)
		if step%4 == 3 {
			tick = 60
		}
		state.Tick = tick
		state.SqrtPriceX96 = domain.Amount(clEventTickPrice(tick).String())
		block.Swaps = append(block.Swaps, domain.SwapFact{PoolID: poolID, LogIndex: logIndex, Amount0In: "0", Amount1In: "0", Amount0Out: "0", Amount1Out: "0", Concentrated: &domain.ConcentratedSwapState{SqrtPriceX96: state.SqrtPriceX96, Tick: tick, Liquidity: state.Liquidity}})
		logIndex++
	}
	return block, map[string]*domain.SingletonCLState{poolID: {Core: domain.ConcentratedState{SqrtPriceX96: state.SqrtPriceX96, Tick: state.Tick, Liquidity: state.Liquidity, TickSpacing: 60}}}
}

func TestCLEventVerifySingletonRandomStateMachine(t *testing.T) {
	blocks := make([]domain.FactBlock, 0, 100)
	snapshots := make(map[string]*domain.SingletonCLState)
	for sequence := 0; sequence < 100; sequence++ {
		block, want := clEventVerifySequence(sequence)
		blocks = append(blocks, block)
		for poolID, state := range want {
			snapshots[poolID] = state
		}
	}
	if err := domain.VerifySingletonFactTransitions(context.Background(), blocks, snapshots); err != nil {
		t.Fatalf("100 valid singleton sequences rejected: %v", err)
	}
	mutateAndReject := func(name string, mutate func(*domain.FactBlock, *domain.SingletonCLState)) {
		t.Run(name, func(t *testing.T) {
			block, snap := clEventVerifySequence(0)
			for poolID, state := range snap {
				mutate(&block, state)
				if err := domain.VerifySingletonFactTransitions(context.Background(), []domain.FactBlock{block}, map[string]*domain.SingletonCLState{poolID: state}); err == nil {
					t.Fatal("state corruption accepted")
				}
				return
			}
		})
	}
	mutateAndReject("price-plus-one", func(block *domain.FactBlock, _ *domain.SingletonCLState) {
		last := &block.Swaps[len(block.Swaps)-1].Concentrated
		(*last).SqrtPriceX96 = domain.Amount(new(big.Int).Add(clEventTickPrice(0), big.NewInt(1)).String())
	})
	mutateAndReject("liquidity-plus-one", func(block *domain.FactBlock, _ *domain.SingletonCLState) {
		last := &block.Swaps[len(block.Swaps)-1].Concentrated
		(*last).Liquidity = domain.Amount(new(big.Int).Add((*last).Liquidity.Big(), big.NewInt(1)).String())
	})
	mutateAndReject("tick-plus-one", func(block *domain.FactBlock, _ *domain.SingletonCLState) {
		last := &block.Swaps[len(block.Swaps)-1].Concentrated
		(*last).Tick++
	})
	mutateAndReject("missing-position", func(block *domain.FactBlock, _ *domain.SingletonCLState) {
		if len(block.Liquidity) > 2 {
			block.Liquidity = append(block.Liquidity[:1], block.Liquidity[2:]...)
		}
	})
	mutateAndReject("duplicate-position", func(block *domain.FactBlock, _ *domain.SingletonCLState) {
		if len(block.Liquidity) > 1 {
			block.Liquidity = append(block.Liquidity, block.Liquidity[1])
		}
	})
	mutateAndReject("order-swap", func(block *domain.FactBlock, _ *domain.SingletonCLState) {
		if len(block.Liquidity) > 1 && len(block.Swaps) > 0 {
			block.Liquidity[1].LogIndex, block.Swaps[0].LogIndex = block.Swaps[0].LogIndex, block.Liquidity[1].LogIndex
		}
	})
}

func clEventQualifiedV3Pool() config.PoolConfig {
	return config.PoolConfig{ID: clEventHighAddress(0x4400), Protocol: "uniswap-v3", Token0: clEventAddress(1), Token1: clEventAddress(2), V3: &config.V3PoolConfig{ExpectedFactory: clEventHighAddress(0x5500), ExpectedCodeSHA256: strings.Repeat("6", 64)}}
}

func clEventQualifiedSwap(poolID string, i int) Log {
	price := clEventTickPrice(0)
	return Log{Address: poolID, TxIndex: "0x0", Index: "0x" + new(big.Int).SetInt64(int64(i)).Text(16), Topics: []string{v3SwapTopic, clEventPaddedAddress(3), clEventPaddedAddress(4)}, Data: eventHex(eventWord(big.NewInt(1)), eventWord(big.NewInt(-1)), eventWord(price), eventWord(big.NewInt(0)), eventWord(big.NewInt(0)))}
}

func TestCLEventQualifiedAndBlockEntries150(t *testing.T) {
	block := domain.BlockRef{ChainKey: "evm:1", Number: 1, Hash: "0x" + strings.Repeat("aa", 32), ParentHash: "0x" + strings.Repeat("bb", 32), TimestampMS: 1}
	pool := clEventQualifiedV3Pool()
	receipts := make([]Receipt, 150)
	for i := range receipts {
		receipts[i] = Receipt{Logs: []Log{clEventQualifiedSwap(pool.ID, i)}}
	}
	for _, decode := range []func() (int, error){
		func() (int, error) {
			f, err := decodeQualifiedFacts(context.Background(), block, receipts, []config.PoolConfig{pool}, domain.NativeUniswapV3SwapDecoder)
			return len(f.Swaps), err
		},
		func() (int, error) {
			f, err := decodeBlockFacts(context.Background(), block, receipts, []config.PoolConfig{pool}, domain.NativeUniswapV3SwapDecoder)
			return len(f.Swaps), err
		},
	} {
		count, err := decode()
		if err != nil || count != 150 {
			t.Fatalf("entry count=%d err=%v", count, err)
		}
	}
}

func TestCLEventPancakeSlipstreamReceiptCombinations(t *testing.T) {
	block := domain.BlockRef{ChainKey: "evm:56", Number: 2, Hash: "0x" + strings.Repeat("cc", 32), ParentHash: "0x" + strings.Repeat("dd", 32), TimestampMS: 2}
	pancake := config.PoolConfig{ID: clEventHighAddress(0x4500), Protocol: "pancake-v3", Token0: clEventAddress(1), Token1: clEventAddress(2), V3: &config.V3PoolConfig{ExpectedFactory: clEventHighAddress(0x5600), ExpectedCodeSHA256: strings.Repeat("8", 64)}}
	slip := config.PoolConfig{ID: clEventHighAddress(0x4600), Protocol: "aerodrome-slipstream", Token0: clEventAddress(1), Token1: clEventAddress(2), V3: &config.V3PoolConfig{ExpectedFactory: clEventHighAddress(0x5700), ExpectedFactoryCodeSHA256: strings.Repeat("9", 64), ExpectedCodeSHA256: strings.Repeat("a", 64)}}
	price := clEventTickPrice(0)
	receipts := make([]Receipt, 4)
	for i := range receipts {
		receipts[i].Logs = []Log{
			{Address: pancake.ID, TxIndex: "0x0", Index: "0x0", Topics: []string{pancakeV3SwapTopic, clEventPaddedAddress(3), clEventPaddedAddress(4)}, Data: eventHex(eventWord(big.NewInt(1)), eventWord(big.NewInt(-1)), eventWord(price), eventWord(big.NewInt(0)), eventWord(big.NewInt(0)), eventWord(big.NewInt(0)), eventWord(big.NewInt(0)))},
			{Address: slip.ID, TxIndex: "0x0", Index: "0x1", Topics: []string{v3SwapTopic, clEventPaddedAddress(3), clEventPaddedAddress(4)}, Data: eventHex(eventWord(big.NewInt(1)), eventWord(big.NewInt(-1)), eventWord(price), eventWord(big.NewInt(0)), eventWord(big.NewInt(0)))},
			{Address: "0x" + strings.Repeat("ff", 20), Topics: []string{v3SwapTopic}, Data: "0x"},
			{Address: pancake.ID, Topics: nil, Data: "0x"},
		}
	}
	for _, tc := range []struct {
		version string
		pool    config.PoolConfig
		want    int
	}{{domain.NativeBNBPancakeSwapDecoder, pancake, 4}, {domain.NativeSlipstreamSwapDecoder, slip, 4}} {
		pools := []config.PoolConfig{tc.pool}
		entryBlock := block
		if tc.version == domain.NativeSlipstreamSwapDecoder {
			entryBlock.ChainKey = "evm:8453"
		}
		facts, err := decodeSwapFactsContext(context.Background(), entryBlock, receipts, pools, tc.version, false)
		if err != nil || len(facts) != tc.want {
			t.Fatalf("version=%s facts=%d err=%v", tc.version, len(facts), err)
		}
		qualified, err := decodeQualifiedFacts(context.Background(), entryBlock, receipts, pools, tc.version)
		if err != nil || len(qualified.Swaps) != tc.want {
			t.Fatalf("qualified version=%s facts=%d err=%v", tc.version, len(qualified.Swaps), err)
		}
	}
}

func clEventProtocolLog(pool config.PoolConfig, topic string, pancake bool, tx, index uint64) Log {
	price := new(big.Int).Lsh(big.NewInt(1), 96)
	words := [][]byte{eventWord(big.NewInt(1)), eventWord(big.NewInt(-1)), eventWord(price), eventWord(big.NewInt(0)), eventWord(big.NewInt(0))}
	if pancake {
		words = append(words, eventWord(big.NewInt(0)), eventWord(big.NewInt(0)))
	}
	return Log{Address: pool.ID, TxIndex: "0x" + new(big.Int).SetUint64(tx).Text(16), Index: "0x" + new(big.Int).SetUint64(index).Text(16), Topics: []string{topic, clEventPaddedAddress(3), clEventPaddedAddress(4)}, Data: eventHex(words...)}
}

func clEventProtocolRandomLog(pool config.PoolConfig, topic string, pancake bool, r *rand.Rand, tx, index uint64, block domain.BlockRef, concentrated bool) (Log, domain.SwapFact) {
	mag0 := new(big.Int).Rand(r, new(big.Int).Lsh(big.NewInt(1), 200))
	mag1 := new(big.Int).Rand(r, new(big.Int).Lsh(big.NewInt(1), 200))
	mag0.Add(mag0, big.NewInt(1))
	mag1.Add(mag1, big.NewInt(1))
	var amount0, amount1 *big.Int
	switch index % 5 {
	case 0:
		amount0, amount1 = mag0, new(big.Int).Neg(mag1)
	case 1:
		amount0, amount1 = new(big.Int).Neg(mag0), mag1
	case 2:
		amount0, amount1 = mag0, big.NewInt(0)
	case 3:
		amount0, amount1 = big.NewInt(0), new(big.Int).Neg(mag1)
	default:
		amount0, amount1 = new(big.Int).Neg(mag0), mag1
	}
	ticks := []int32{-887272, -60, -1, 0, 1, 60, 887271}
	tick := ticks[int(index%uint64(len(ticks)))]
	price := clEventTickPrice(tick)
	liquidity := new(big.Int).Rand(r, new(big.Int).Lsh(big.NewInt(1), 128))
	words := [][]byte{eventWord(amount0), eventWord(amount1), eventWord(price), eventWord(liquidity), eventWord(big.NewInt(int64(tick)))}
	if pancake {
		fees := [2]*big.Int{big.NewInt(0), big.NewInt(0)}
		for j, amount := range []*big.Int{amount0, amount1} {
			if amount.Sign() > 0 {
				fees[j] = new(big.Int).Rand(r, new(big.Int).Add(amount, big.NewInt(1)))
				if fees[j].BitLen() > 128 {
					fees[j].SetUint64(uint64(index%1024 + 1))
				}
			}
			words = append(words, eventWord(fees[j]))
		}
	}
	txHash := "0x" + strings.Repeat("cd", 32)
	log := Log{Address: pool.ID, TxHash: txHash, TxIndex: fmt.Sprintf("0x%x", tx), Index: fmt.Sprintf("0x%x", index), Topics: []string{topic, clEventPaddedAddress(int(index + 100)), clEventPaddedAddress(int(index + 200))}, Data: eventHex(words...)}
	amounts := clEventSwapAmountsWant(amount0, amount1)
	fact := domain.SwapFact{EventID: clEventIndependentEventID(block, tx, index), TxHash: txHash, TxIndex: tx, LogIndex: index, PoolID: pool.ID, Token0: pool.Token0, Token1: pool.Token1, Amount0In: amounts[0], Amount1In: amounts[1], Amount0Out: amounts[2], Amount1Out: amounts[3]}
	if concentrated {
		fact.Concentrated = &domain.ConcentratedSwapState{SqrtPriceX96: domain.Amount(price.String()), Tick: tick, Liquidity: domain.Amount(liquidity.String())}
	}
	return log, fact
}

func clEventAssertSwapFacts(t *testing.T, facts, expected []domain.SwapFact) {
	t.Helper()
	if !reflect.DeepEqual(facts, expected) {
		t.Fatalf("facts differ\ngot=%#v\nwant=%#v", facts, expected)
	}
}

func TestCLEventProtocolEntryRandomizedSamples(t *testing.T) {
	cases := []struct {
		name, chain, version, topic string
		pool                        config.PoolConfig
		pancake                     bool
	}{
		{"v3", "evm:1", domain.NativeUniswapV3SwapDecoder, v3SwapTopic, clEventQualifiedV3Pool(), false},
		{"pancake-v3", "evm:56", domain.NativeBNBPancakeSwapDecoder, pancakeV3SwapTopic, config.PoolConfig{ID: clEventHighAddress(0x4500), Protocol: "pancake-v3", Token0: clEventAddress(1), Token1: clEventAddress(2), V3: &config.V3PoolConfig{ExpectedFactory: clEventHighAddress(0x5600), ExpectedCodeSHA256: strings.Repeat("8", 64)}}, true},
		{"slipstream", "evm:8453", domain.NativeSlipstreamSwapDecoder, v3SwapTopic, config.PoolConfig{ID: clEventHighAddress(0x4600), Protocol: "aerodrome-slipstream", Token0: clEventAddress(1), Token1: clEventAddress(2), V3: &config.V3PoolConfig{ExpectedFactory: clEventHighAddress(0x5700), ExpectedFactoryCodeSHA256: strings.Repeat("9", 64), ExpectedCodeSHA256: strings.Repeat("a", 64)}}, false},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			block := domain.BlockRef{ChainKey: tc.chain, Number: 3, Hash: "0x" + strings.Repeat("ce", 32), ParentHash: "0x" + strings.Repeat("ef", 32), TimestampMS: 3}
			for sample := 0; sample < 150; sample++ {
				rng := rand.New(rand.NewSource(int64(0xC1E50000 + sample)))
				receipts := make([]Receipt, 2+sample%3)
				expectedNormal := make([]domain.SwapFact, 0)
				expectedConcentrated := make([]domain.SwapFact, 0)
				for ri := range receipts {
					count := 3 + (sample+ri)%18
					receipts[ri].Logs = make([]Log, 0, count)
					for li := 0; li < count; li++ {
						index := uint64(sample*10000 + ri*100 + li)
						switch li % 4 {
						case 0:
							log, wantConcentrated := clEventProtocolRandomLog(tc.pool, tc.topic, tc.pancake, rng, uint64(ri), index, block, true)
							normal := wantConcentrated
							normal.Concentrated = nil
							receipts[ri].Logs = append(receipts[ri].Logs, log)
							expectedNormal = append(expectedNormal, normal)
							expectedConcentrated = append(expectedConcentrated, wantConcentrated)
						case 1:
							log, _ := clEventProtocolRandomLog(tc.pool, tc.topic, tc.pancake, rng, uint64(ri), index, block, false)
							log.Address = "0x" + strings.Repeat("ff", 20)
							receipts[ri].Logs = append(receipts[ri].Logs, log)
						case 2:
							receipts[ri].Logs = append(receipts[ri].Logs, Log{Address: tc.pool.ID, Topics: nil, Data: "0x"})
						default:
							receipts[ri].Logs = append(receipts[ri].Logs, Log{Address: tc.pool.ID, Topics: []string{"0x" + strings.Repeat("12", 32)}, Data: "0x"})
						}
					}
				}
				facts, err := decodeSwapFactsContext(context.Background(), block, receipts, []config.PoolConfig{tc.pool}, tc.version, false)
				if err != nil || len(facts) != len(expectedNormal) {
					t.Fatalf("sample=%d context facts=%d want=%d err=%v", sample, len(facts), len(expectedNormal), err)
				}
				clEventAssertSwapFacts(t, facts, expectedNormal)
				facts, err = decodeSwapFactsContext(context.Background(), block, receipts, []config.PoolConfig{tc.pool}, tc.version, true)
				if err != nil || len(facts) != len(expectedConcentrated) {
					t.Fatalf("sample=%d concentrated facts=%d want=%d err=%v", sample, len(facts), len(expectedConcentrated), err)
				}
				clEventAssertSwapFacts(t, facts, expectedConcentrated)
				qualified, err := decodeQualifiedFacts(context.Background(), block, receipts, []config.PoolConfig{tc.pool}, tc.version)
				if err != nil || len(qualified.Swaps) != len(expectedNormal) {
					t.Fatalf("sample=%d qualified facts=%d want=%d err=%v", sample, len(qualified.Swaps), len(expectedNormal), err)
				}
				clEventAssertSwapFacts(t, qualified.Swaps, expectedNormal)
				blockFacts, err := decodeBlockFacts(context.Background(), block, receipts, []config.PoolConfig{tc.pool}, tc.version)
				if err != nil || len(blockFacts.Swaps) != len(expectedNormal) {
					t.Fatalf("sample=%d block facts=%d want=%d err=%v", sample, len(blockFacts.Swaps), len(expectedNormal), err)
				}
				clEventAssertSwapFacts(t, blockFacts.Swaps, expectedNormal)
				bad := append([]Receipt(nil), receipts...)
				bad[0].Logs = append([]Log(nil), receipts[0].Logs...)
				bad[0].Logs[0].Data = "0x01"
				if got, err := decodeSwapFactsContext(context.Background(), block, bad, []config.PoolConfig{tc.pool}, tc.version, false); err == nil || got != nil {
					t.Fatalf("sample=%d malformed context was accepted or returned partial facts: %#v %v", sample, got, err)
				}
				if got, err := decodeQualifiedFacts(context.Background(), block, bad, []config.PoolConfig{tc.pool}, tc.version); err == nil || got.Swaps != nil {
					t.Fatalf("sample=%d malformed qualified block was accepted or returned partial facts: %#v %v", sample, got, err)
				}
				if got, err := decodeBlockFacts(context.Background(), block, bad, []config.PoolConfig{tc.pool}, tc.version); err == nil || got.Swaps != nil || got.Liquidity != nil {
					t.Fatalf("sample=%d malformed block was accepted or returned partial facts: %#v %v", sample, got, err)
				}
				badTopics := append([]Receipt(nil), receipts...)
				badTopics[0].Logs = append([]Log(nil), receipts[0].Logs...)
				badTopics[0].Logs[0].Topics = badTopics[0].Logs[0].Topics[:2]
				if got, err := decodeSwapFactsContext(context.Background(), block, badTopics, []config.PoolConfig{tc.pool}, tc.version, false); err == nil || got != nil {
					t.Fatalf("sample=%d short topics were accepted or returned partial facts: %#v %v", sample, got, err)
				}
			}
		})
	}
}

func clEventValidSingletonConfig() config.PoolConfig {
	manager, token0, token1 := "0x"+strings.Repeat("ab", 20), clEventAddress(0x101), clEventAddress(0x202)
	id := clEventIndependentSingletonPoolID("uniswap-v4", manager, token0, token1, 3000, 60, "")
	return config.PoolConfig{ID: manager + "/" + id, Protocol: "uniswap-v4", Token0: token0, Token1: token1, FeeNumerator: 3000, FeeDenominator: 1_000_000, SingletonCL: &config.SingletonCLPoolConfig{Manager: manager, ExpectedManagerCodeSHA256: strings.Repeat("7", 64), PoolID: id, LPFee: 3000, TickSpacing: 60}}
}

func TestCLEventSingletonHistoryFiltering(t *testing.T) {
	pool := clEventValidSingletonConfig()
	price := clEventTickPrice(0)
	valid := Log{Address: pool.SingletonCL.Manager, TxIndex: "0x0", Index: "0x0", Topics: []string{v4HistorySwapTopic, pool.SingletonCL.PoolID, clEventSingletonAddressWord(1)}, Data: eventHex(eventWord(big.NewInt(-1)), eventWord(big.NewInt(1)), eventWord(price), eventWord(big.NewInt(0)), eventWord(big.NewInt(0)), eventWord(big.NewInt(3000)))}
	facts := domain.FactBlock{}
	if err := decodeSingletonHistory(context.Background(), &facts, []Receipt{{Logs: []Log{valid}}}, []config.PoolConfig{pool}, 1, false); err != nil || len(facts.Swaps) != 1 {
		t.Fatalf("valid singleton history facts=%d err=%v", len(facts.Swaps), err)
	}
	unknown := valid
	unknown.Topics = append([]string(nil), valid.Topics...)
	unknown.Topics[1] = eventHex(eventWord(big.NewInt(99)))
	facts = domain.FactBlock{}
	if err := decodeSingletonHistory(context.Background(), &facts, []Receipt{{Logs: []Log{unknown}}}, []config.PoolConfig{pool}, 1, false); err != nil || len(facts.Swaps) != 0 {
		t.Fatalf("unknown pool should be filtered facts=%d err=%v", len(facts.Swaps), err)
	}
	wrongProtocol := valid
	wrongProtocol.Topics = append([]string(nil), valid.Topics...)
	wrongProtocol.Topics[0] = infinityCLHistorySwapTopic
	facts = domain.FactBlock{}
	if err := decodeSingletonHistory(context.Background(), &facts, []Receipt{{Logs: []Log{wrongProtocol}}}, []config.PoolConfig{pool}, 2, true); err == nil {
		t.Fatal("protocol topic mismatch accepted")
	}
	initialize := Log{Address: pool.SingletonCL.Manager, TxIndex: "0x0", Index: "0x1", Topics: []string{v4HistoryInitializeTopic, pool.SingletonCL.PoolID, clEventPaddedAddress(0x101), clEventPaddedAddress(0x202)}, Data: eventHex(eventWord(big.NewInt(3000)), eventWord(big.NewInt(60)), eventWord(big.NewInt(0)), eventWord(price), eventWord(big.NewInt(0)))}
	for name, mutate := range map[string]func(*Log){
		"currency-mismatch": func(l *Log) { l.Topics[2] = clEventPaddedAddress(0x303) },
		"spacing-mismatch": func(l *Log) {
			b, _ := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
			copy(b[32:64], eventWord(big.NewInt(61)))
			l.Data = eventHex(b)
		},
	} {
		t.Run(name, func(t *testing.T) {
			bad := initialize
			bad.Topics = append([]string(nil), initialize.Topics...)
			mutate(&bad)
			facts = domain.FactBlock{}
			if err := decodeSingletonHistory(context.Background(), &facts, []Receipt{{Logs: []Log{bad}}}, []config.PoolConfig{pool}, 1, false); err == nil {
				t.Fatal("singleton initialize corruption accepted")
			}
		})
	}
}
