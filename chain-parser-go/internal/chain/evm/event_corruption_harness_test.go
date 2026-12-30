package evm

import (
	"encoding/hex"
	"fmt"
	"math/big"
	"math/rand"
	"reflect"
	"sort"
	"strings"
	"testing"
)

// eventField describes one ABI word. topic is -1 for a data word, otherwise
// the topic index. bits is the declared width; a 256-bit unsigned word has no
// invalid encoding, so only its decoded value is checked.
type eventField struct {
	name        string
	topic, word int
	bits        int
	signed      bool
}

// eventSpec binds one decoder to an independently encoded log. tolerated names
// a corruption the decoder does not own; the decoded value must then still
// equal the uncorrupted expectation, so silent damage can never be tolerated.
type eventSpec struct {
	name          string
	topics, words int
	fields        []eventField
	build         func(r *rand.Rand, i int) (Log, any)
	decode        func(Log) (any, error)
	semantic      map[string]func(r *rand.Rand, l *Log)
	tolerated     map[string]string
}

type eventReport struct {
	legal, corrupted int
	rejected         map[string]int
	tolerated        map[string]int
	codes            map[string]int
}

func eventWord(v *big.Int) []byte {
	x := new(big.Int).Set(v)
	if x.Sign() < 0 {
		x.Add(x, new(big.Int).Lsh(big.NewInt(1), 256))
	}
	return x.FillBytes(make([]byte, 32))
}

func eventHex(words ...[]byte) string {
	var b []byte
	for _, w := range words {
		b = append(b, w...)
	}
	return "0x" + hex.EncodeToString(b)
}

// eventValue returns a boundary-heavy value that fits the declared width.
func eventValue(r *rand.Rand, bits int, signed bool) *big.Int {
	if signed {
		bits--
	}
	limit := new(big.Int).Lsh(big.NewInt(1), uint(bits))
	v := new(big.Int)
	switch r.Intn(6) {
	case 0:
	case 1:
		v.Sub(limit, big.NewInt(1))
	case 2:
		v.Lsh(big.NewInt(1), uint(r.Intn(bits)))
	case 3:
		v.Sub(new(big.Int).Lsh(big.NewInt(1), uint(r.Intn(bits)+1)), big.NewInt(1))
	default:
		v.Rand(r, new(big.Int).Lsh(big.NewInt(1), uint(r.Intn(bits)+1)))
	}
	if signed && r.Intn(2) == 0 {
		v.Neg(v)
		if r.Intn(4) == 0 {
			v.Neg(limit)
		}
	}
	return v
}

func cloneEventLog(l Log) Log {
	l.Topics = append([]string(nil), l.Topics...)
	return l
}

func eventCorruptions(s eventSpec, base Log, r *rand.Rand) (map[string]Log, error) {
	out := map[string]Log{}
	edit := func(name string, f func(*Log)) {
		l := cloneEventLog(base)
		f(&l)
		out[name] = l
	}
	edit("topics-empty", func(l *Log) { l.Topics = nil })
	edit("topics-short", func(l *Log) { l.Topics = l.Topics[:len(l.Topics)-1] })
	edit("topics-long", func(l *Log) { l.Topics = append(l.Topics, eventHex(make([]byte, 32))) })
	if s.words > 0 {
		edit("data-empty", func(l *Log) { l.Data = "0x" })
		edit("data-short-byte", func(l *Log) { l.Data = l.Data[:len(l.Data)-2] })
		edit("data-short-word", func(l *Log) { l.Data = l.Data[:len(l.Data)-64] })
	}
	edit("data-long-byte", func(l *Log) { l.Data += "00" })
	edit("data-long-word", func(l *Log) { l.Data += strings.Repeat("00", 32) })
	edit("data-odd-digit", func(l *Log) { l.Data += "0" })
	edit("data-not-hex", func(l *Log) { l.Data = l.Data[:len(l.Data)-1] + "g" })
	for _, f := range s.fields {
		flips := map[string]int{}
		if f.bits < 256 {
			flips["next-bit"], flips["top-bit"] = f.bits, 255
		}
		for name, bit := range flips {
			raw, offset := base.Data, f.word*32
			if f.topic >= 0 {
				raw, offset = base.Topics[f.topic], 0
			}
			b, err := hex.DecodeString(strings.TrimPrefix(raw, "0x"))
			if err != nil || offset+32 > len(b) {
				return nil, fmt.Errorf("%s field %s does not exist in the legal log", s.name, f.name)
			}
			b[offset+31-bit/8] ^= 1 << (bit % 8)
			edit("field-"+f.name+"-"+name, func(l *Log) {
				if f.topic >= 0 {
					l.Topics[f.topic] = eventHex(b)
				} else {
					l.Data = eventHex(b)
				}
			})
		}
	}
	for name, f := range s.semantic {
		edit("semantic-"+name, func(l *Log) { f(r, l) })
	}
	return out, nil
}

func eventDecodeOnce(s eventSpec, l Log) (got any, err error, panicked any) {
	defer func() { panicked = recover() }()
	got, err = s.decode(cloneEventLog(l))
	return got, err, nil
}

func checkEventSpec(s eventSpec, seed int64) (eventReport, error) {
	report := eventReport{rejected: map[string]int{}, tolerated: map[string]int{}, codes: map[string]int{}}
	covered := map[[2]int]bool{}
	for _, f := range s.fields {
		if f.topic >= 0 {
			covered[[2]int{f.topic, 0}] = true
		} else {
			covered[[2]int{-1, f.word}] = true
		}
	}
	for i := 1; i < s.topics; i++ {
		if !covered[[2]int{i, 0}] {
			return report, fmt.Errorf("%s topic %d is not described", s.name, i)
		}
	}
	for i := 0; i < s.words; i++ {
		if !covered[[2]int{-1, i}] {
			return report, fmt.Errorf("%s data word %d is not described", s.name, i)
		}
	}
	r := rand.New(rand.NewSource(seed))
	logs, wants := map[string]bool{}, map[string]bool{}
	usedTolerance := map[string]bool{}
	for i := 0; i < 20000 && len(logs) < 150; i++ {
		base, want := s.build(r, i)
		if len(base.Topics) != s.topics || len(base.Data) != 2+64*s.words {
			return report, fmt.Errorf("%s sample %d has %d topics and %d data characters", s.name, i, len(base.Topics), len(base.Data))
		}
		key := strings.Join(base.Topics, "|") + "|" + base.Data
		if logs[key] {
			continue
		}
		snapshot := cloneEventLog(base)
		got, err, panicked := eventDecodeOnce(s, base)
		if panicked != nil || err != nil || !reflect.DeepEqual(got, want) {
			return report, fmt.Errorf("%s seed %d sample %d log %+v: got %#v want %#v err %v panic %v", s.name, seed, i, base, got, want, err, panicked)
		}
		logs[key] = true
		wants[fmt.Sprintf("%#v", want)] = true
		report.legal++
		bad, err := eventCorruptions(s, base, r)
		if err != nil {
			return report, err
		}
		names := make([]string, 0, len(bad))
		for name := range bad {
			names = append(names, name)
		}
		sort.Strings(names)
		for _, name := range names {
			l := bad[name]
			if reflect.DeepEqual(l, snapshot) {
				return report, fmt.Errorf("%s corruption %s changed nothing", s.name, name)
			}
			got, err, panicked := eventDecodeOnce(s, l)
			if panicked != nil {
				return report, fmt.Errorf("%s seed %d sample %d corruption %s panicked: %v log %+v", s.name, seed, i, name, panicked, l)
			}
			report.corrupted++
			switch {
			case err != nil:
				report.rejected[name]++
				report.codes[err.Error()]++
			case s.tolerated[name] == "":
				return report, fmt.Errorf("%s seed %d sample %d accepted corruption %s log %+v as %#v", s.name, seed, i, name, l, got)
			case !reflect.DeepEqual(got, want):
				return report, fmt.Errorf("%s seed %d sample %d corruption %s silently changed the result log %+v got %#v want %#v", s.name, seed, i, name, l, got, want)
			default:
				report.tolerated[name]++
				usedTolerance[name] = true
			}
		}
		if !reflect.DeepEqual(base, snapshot) {
			return report, fmt.Errorf("%s sample %d was modified by a corruption", s.name, i)
		}
	}
	if len(logs) < 150 || len(wants) < 100 {
		return report, fmt.Errorf("%s has %d distinct logs and %d distinct results", s.name, len(logs), len(wants))
	}
	for name := range s.tolerated {
		if !usedTolerance[name] {
			return report, fmt.Errorf("%s tolerates %s but never needs to", s.name, name)
		}
	}
	return report, nil
}

func runEventSpec(t *testing.T, s eventSpec, seed int64) {
	t.Helper()
	t.Run(s.name, func(t *testing.T) {
		report, err := checkEventSpec(s, seed)
		if err != nil {
			t.Fatal(err)
		}
		t.Logf("spec=%s legal=%d corrupted=%d categories=%d tolerated=%v codes=%v", s.name, report.legal, report.corrupted, len(report.rejected), report.tolerated, report.codes)
	})
}

// The harness itself must reject the mistakes it exists to find.
func TestEventHarnessDetectsBrokenDecodersAndSpecs(t *testing.T) {
	word := func(l Log, i int) ([]byte, error) {
		b, err := hex.DecodeString(strings.TrimPrefix(l.Data, "0x"))
		if err != nil || len(b) != 64 || len(l.Topics) != 2 {
			return nil, fmt.Errorf("SHAPE")
		}
		return b[i*32 : i*32+32], nil
	}
	good := func() eventSpec {
		return eventSpec{name: "toy", topics: 2, words: 2,
			fields: []eventField{{"who", 1, 0, 160, false}, {"amount", -1, 0, 112, false}, {"tick", -1, 1, 24, true}},
			build: func(r *rand.Rand, _ int) (Log, any) {
				who, amount, tick := eventValue(r, 160, false), eventValue(r, 112, false), eventValue(r, 24, true)
				return Log{Topics: []string{"0x01", eventHex(eventWord(who))}, Data: eventHex(eventWord(amount), eventWord(tick))}, [3]string{who.String(), amount.String(), tick.String()}
			},
			decode: func(l Log) (any, error) {
				a, err := word(l, 0)
				if err != nil {
					return nil, err
				}
				b, _ := word(l, 1)
				who, err := hex.DecodeString(strings.TrimPrefix(l.Topics[1], "0x"))
				if err != nil {
					return nil, err
				}
				w, x, y := new(big.Int).SetBytes(who), new(big.Int).SetBytes(a), new(big.Int).SetBytes(b)
				if y.Bit(255) == 1 {
					y.Sub(y, new(big.Int).Lsh(big.NewInt(1), 256))
				}
				limit := big.NewInt(1 << 23)
				if w.BitLen() > 160 || x.BitLen() > 112 || y.Cmp(limit) >= 0 || y.Cmp(new(big.Int).Neg(limit)) < 0 {
					return nil, fmt.Errorf("WIDTH")
				}
				return [3]string{w.String(), x.String(), y.String()}, nil
			}}
	}
	if report, err := checkEventSpec(good(), 1); err != nil || report.legal != 150 || len(report.codes) != 2 {
		t.Fatalf("correct decoder rejected: %+v %v", report, err)
	}
	for name, breakSpec := range map[string]func(*eventSpec){
		"panic": func(s *eventSpec) {
			d := s.decode
			s.decode = func(l Log) (any, error) { _ = l.Topics[0]; return d(l) }
		},
		"truncated width": func(s *eventSpec) {
			d := s.decode
			s.decode = func(l Log) (any, error) {
				if len(l.Data) == 130 {
					l.Data = "0x" + strings.Repeat("0", 36) + l.Data[38:]
				}
				return d(l)
			}
		},
		"undescribed word": func(s *eventSpec) { s.fields = s.fields[:2] },
		"constant sample": func(s *eventSpec) {
			l, w := s.build(rand.New(rand.NewSource(1)), 0)
			s.build = func(*rand.Rand, int) (Log, any) { return cloneEventLog(l), w }
		},
		"unneeded tolerance": func(s *eventSpec) { s.tolerated = map[string]string{"field-who-top-bit": "x"} },
		"tolerated damage": func(s *eventSpec) {
			d := s.decode
			s.decode = func(l Log) (any, error) {
				if v, err := d(l); err == nil || len(l.Data) != 130 {
					return v, err
				}
				return [3]string{"damaged"}, nil
			}
			s.tolerated = map[string]string{"field-amount-next-bit": "x", "field-amount-top-bit": "x", "field-tick-next-bit": "x", "field-tick-top-bit": "x", "field-who-next-bit": "x", "field-who-top-bit": "x", "topics-empty": "x", "topics-short": "x", "topics-long": "x", "data-not-hex": "x"}
		},
		"no-op corruption": func(s *eventSpec) { s.semantic = map[string]func(*rand.Rand, *Log){"none": func(*rand.Rand, *Log) {}} },
	} {
		s := good()
		breakSpec(&s)
		if _, err := checkEventSpec(s, 1); err == nil {
			t.Fatalf("harness accepted %s", name)
		} else {
			t.Logf("%s: %.120s", name, err)
		}
	}
}
