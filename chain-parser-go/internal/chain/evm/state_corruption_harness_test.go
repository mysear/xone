package evm

import (
	"bytes"
	"context"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"reflect"
	"sort"
	"strings"
	"sync"
	"testing"
	"time"

	"xone/chain-parser-go/internal/rpc"
)

// stateReply is one distinct RPC request answered with a hex string during a
// successful read. Its key includes the parameters, so concurrent readers can
// be corrupted without depending on request order.
type stateReply struct {
	key, method, params string
	result              []byte
}

type stateCorruption struct {
	name string
	word int // -1 when the whole reply changes
	data []byte
	null bool
}

type stateCorruptingTransport struct {
	base    http.RoundTripper
	mu      sync.Mutex
	replies map[string]stateReply
	key     string
	change  *stateCorruption
	applied int
}

func (c *stateCorruptingTransport) RoundTrip(req *http.Request) (*http.Response, error) {
	request, err := io.ReadAll(req.Body)
	if err != nil {
		return nil, err
	}
	_ = req.Body.Close()
	forwarded := req.Clone(req.Context())
	forwarded.Body = io.NopCloser(bytes.NewReader(request))
	forwarded.ContentLength = int64(len(request))
	resp, err := c.base.RoundTrip(forwarded)
	if err != nil {
		return nil, err
	}
	body, err := io.ReadAll(resp.Body)
	if err != nil {
		return nil, err
	}
	_ = resp.Body.Close()
	var call struct {
		Method string          `json:"method"`
		Params json.RawMessage `json:"params"`
	}
	if err := json.Unmarshal(request, &call); err != nil {
		return nil, fmt.Errorf("state corruption transport needs single requests: %w", err)
	}
	var reply map[string]json.RawMessage
	if err := json.Unmarshal(body, &reply); err != nil {
		return nil, err
	}
	var text string
	if json.Unmarshal(reply["result"], &text) == nil && strings.HasPrefix(text, "0x") && len(text)%2 == 0 {
		if raw, err := hex.DecodeString(text[2:]); err == nil {
			key := call.Method + string(call.Params)
			c.mu.Lock()
			if c.replies != nil {
				c.replies[key] = stateReply{key, call.Method, string(call.Params), raw}
			}
			if c.change != nil && key == c.key {
				c.applied++
				reply["result"] = json.RawMessage("null")
				if !c.change.null {
					reply["result"], _ = json.Marshal("0x" + hex.EncodeToString(c.change.data))
				}
				body, _ = json.Marshal(reply)
			}
			c.mu.Unlock()
		}
	}
	resp.Body = io.NopCloser(bytes.NewReader(body))
	resp.ContentLength = int64(len(body))
	return resp, nil
}

func stateCorruptions(result []byte) []stateCorruption {
	out := []stateCorruption{{name: "null", word: -1, null: true}}
	whole := func(name string, data []byte) {
		if !bytes.Equal(data, result) {
			out = append(out, stateCorruption{name: name, word: -1, data: data})
		}
	}
	whole("empty", nil)
	whole("long-byte", append(bytes.Clone(result), 0))
	whole("long-word", append(bytes.Clone(result), make([]byte, 32)...))
	if len(result) > 0 {
		whole("short-byte", bytes.Clone(result[:len(result)-1]))
	}
	if len(result) >= 32 {
		whole("short-word", bytes.Clone(result[:len(result)-32]))
	}
	for w := 0; w < len(result)/32; w++ {
		word := func(name string, edit func([]byte)) {
			b := bytes.Clone(result)
			edit(b[w*32 : w*32+32])
			if !bytes.Equal(b, result) {
				out = append(out, stateCorruption{name: name, word: w, data: b})
			}
		}
		word("top-bit", func(b []byte) { b[0] ^= 0x80 })
		word("low-bit", func(b []byte) { b[31] ^= 1 })
		word("zero", func(b []byte) { clear(b) })
		word("ones", func(b []byte) {
			for i := range b {
				b[i] = 0xff
			}
		})
	}
	return out
}

// stateReader describes one complete offline protocol read. ignored explains
// why a change that is accepted may leave the state untouched; every other
// accepted change must be visible in the state. verify optionally compares the
// accepted state with an independent decoding of the changed reply.
type stateReader struct {
	name      string
	transport func() http.RoundTripper
	read      func(context.Context, *rpc.Client) (any, error)
	ignored   func(stateReply, stateCorruption) string
	verify    func(reply stateReply, change stateCorruption, got any) error
}

type stateReport struct {
	calls, corrupted, rejected, visible, ignored int
	codes, ignoredReasons                        map[string]int
}

func checkStateReader(s stateReader, limit int) (stateReport, error) {
	report := stateReport{codes: map[string]int{}, ignoredReasons: map[string]int{}}
	run := func(c *stateCorruptingTransport) (got any, err error, panicked any) {
		defer func() { panicked = recover() }()
		client := rpc.New([]string{"memory://state-corruption"}, 5*time.Second, 1<<22)
		client.HTTP.Transport = c
		got, err = s.read(context.Background(), client)
		return got, err, nil
	}
	recorder := &stateCorruptingTransport{base: s.transport(), replies: map[string]stateReply{}}
	want, err, panicked := run(recorder)
	if err != nil || panicked != nil {
		return report, fmt.Errorf("%s baseline failed: %v panic %v", s.name, err, panicked)
	}
	if again, err, _ := run(&stateCorruptingTransport{base: s.transport()}); err != nil || !reflect.DeepEqual(again, want) {
		return report, fmt.Errorf("%s baseline is not repeatable: %v", s.name, err)
	}
	keys := make([]string, 0, len(recorder.replies))
	for key := range recorder.replies {
		keys = append(keys, key)
	}
	sort.Strings(keys)
	if report.calls = len(keys); report.calls == 0 {
		return report, fmt.Errorf("%s made no hex-valued requests", s.name)
	}
	type job struct {
		reply  stateReply
		change stateCorruption
	}
	var jobs []job
	for _, key := range keys {
		for _, change := range stateCorruptions(recorder.replies[key].result) {
			jobs = append(jobs, job{recorder.replies[key], change})
		}
	}
	// A stride keeps every reply represented when a long read must be sampled.
	stride := 1
	if limit > 0 && len(jobs) > limit {
		stride = (len(jobs) + limit - 1) / limit
		for len(jobs)%stride == 0 && stride > 1 {
			stride++
		}
	}
	for i := 0; i < len(jobs); i += stride {
		j := jobs[i]
		c := &stateCorruptingTransport{base: s.transport(), key: j.reply.key, change: &j.change}
		got, err, panicked := run(c)
		at := fmt.Sprintf("%s %s %.200s word %d %s", s.name, j.reply.method, j.reply.params, j.change.word, j.change.name)
		if panicked != nil {
			return report, fmt.Errorf("%s panicked: %v", at, panicked)
		}
		if c.applied == 0 {
			return report, fmt.Errorf("%s was never applied", at)
		}
		report.corrupted++
		if err != nil {
			report.rejected++
			report.codes[err.Error()]++
			continue
		}
		if reflect.DeepEqual(got, want) {
			reason := ""
			if s.ignored != nil {
				reason = s.ignored(j.reply, j.change)
			}
			if reason == "" {
				return report, fmt.Errorf("%s was accepted without any effect on the state", at)
			}
			report.ignored++
			report.ignoredReasons[reason]++
			continue
		}
		report.visible++
		if s.verify != nil {
			if err := s.verify(j.reply, j.change, got); err != nil {
				return report, fmt.Errorf("%s produced a wrong state: %w", at, err)
			}
		}
	}
	if report.rejected == 0 {
		return report, fmt.Errorf("%s rejected nothing", s.name)
	}
	return report, nil
}

func runStateReader(t *testing.T, s stateReader, limit int) stateReport {
	t.Helper()
	report, err := checkStateReader(s, limit)
	if err != nil {
		t.Fatal(err)
	}
	t.Logf("reader=%s calls=%d corrupted=%d rejected=%d visible=%d ignored=%v codes=%v", s.name, report.calls, report.corrupted, report.rejected, report.visible, report.ignoredReasons, report.codes)
	return report
}
