package rpc

// This file intentionally contains a small, independent interpreter for the
// source policy.  It is a fault-injection test, rather than a property test
// that merely checks whether a successful response appeared somewhere.

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math/rand"
	"net/http"
	"strings"
	"syscall"
	"testing"
	"time"
)

const (
	rsHash     = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
	rsParent   = "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
	rsGenesis  = "0xcccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
	rsForkHash = "0xdddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd"
)

var rsFaultKinds = []string{
	"ok", "timeout", "connect", "429", "retry30", "retry-date", "retry-bad", "retry-zero", "retry-long", "retry-none",
	"503", "bad-json", "rpc-error", "oversize", "chain", "genesis", "forbidden", "fork", "behind", "null", "missing-hash", "cancel",
}

type rsFault struct{ kind, retry string }
type rsTable map[string]map[string][]rsFault
type rsEvent struct{ url, category, fault string }

// rsTransport looks up a response by endpoint, request category, and the
// number of requests of that category in the current action.  There is no
// process-wide request cursor, so one action cannot desynchronise another.
type rsTransport struct {
	table               rsTable
	events              []rsEvent
	counts              map[string]int
	faults              map[string]int
	requests            int
	cancelAt            int
	cancel              context.CancelFunc
	cancelAfterResponse bool
}

type rsCancelBody struct {
	io.Reader
	cancel context.CancelFunc
}

func (b *rsCancelBody) Close() error {
	if b.cancel != nil {
		b.cancel()
		b.cancel = nil
	}
	return nil
}

func rsCategory(method string, params []any) string {
	switch method {
	case "eth_chainId":
		return "chain"
	case "eth_getBlockByNumber":
		if len(params) > 0 && params[0] == "0x0" {
			return "genesis"
		}
		return "block"
	case "eth_getBlockByHash":
		return "genesis-hash"
	case "eth_getBalance":
		return "balance"
	default:
		return method
	}
}

func rsResponse(body string) *http.Response {
	return &http.Response{StatusCode: http.StatusOK, Body: io.NopCloser(strings.NewReader(body)), Header: make(http.Header)}
}

func (t *rsTransport) RoundTrip(r *http.Request) (*http.Response, error) {
	var q struct {
		Method string `json:"method"`
		Params []any  `json:"params"`
	}
	body, _ := io.ReadAll(r.Body)
	_ = json.Unmarshal(body, &q)
	cat := rsCategory(q.Method, q.Params)
	url := r.URL.String()
	key := url + "|" + cat
	idx := t.counts[key]
	t.counts[key] = idx + 1
	fs := t.table[url][cat]
	if len(fs) == 0 {
		fs = []rsFault{{kind: "ok"}}
	}
	f := fs[idx%len(fs)]
	t.events = append(t.events, rsEvent{url: url, category: cat, fault: f.kind})
	t.faults[f.kind]++
	t.requests++
	if t.cancelAt > 0 && t.requests == t.cancelAt && t.cancel != nil {
		t.cancel()
		t.cancel = nil
		return nil, context.Canceled
	}
	if f.kind == "cancel" && t.cancel != nil {
		t.cancel()
		t.cancel = nil
		return nil, context.Canceled
	}
	if f.kind == "cancel" {
		return nil, syscall.ECONNRESET
	}
	if f.kind == "timeout" {
		<-r.Context().Done()
		return nil, r.Context().Err()
	}
	if f.kind == "connect" {
		return nil, syscall.ECONNRESET
	}
	if f.kind == "oversize" {
		return rsResponse(strings.Repeat("x", 4097)), nil
	}
	if f.kind == "bad-json" {
		return rsResponse("{"), nil
	}
	if f.kind == "429" || strings.HasPrefix(f.kind, "retry") {
		h := make(http.Header)
		if f.retry != "" {
			h.Set("Retry-After", f.retry)
		}
		res := &http.Response{StatusCode: http.StatusTooManyRequests, Body: io.NopCloser(strings.NewReader("busy")), Header: h}
		if t.cancelAfterResponse && t.cancel != nil {
			cancel := t.cancel
			t.cancel = nil
			res.Body = &rsCancelBody{Reader: strings.NewReader("busy"), cancel: cancel}
		}
		return res, nil
	}
	if f.kind == "503" {
		res := &http.Response{StatusCode: http.StatusServiceUnavailable, Body: io.NopCloser(strings.NewReader("busy")), Header: make(http.Header)}
		if t.cancelAfterResponse && t.cancel != nil {
			cancel := t.cancel
			t.cancel = nil
			res.Body = &rsCancelBody{Reader: strings.NewReader("busy"), cancel: cancel}
		}
		return res, nil
	}
	if f.kind == "null" {
		return rsResponse(`{"jsonrpc":"2.0","id":1,"result":null}`), nil
	}
	if f.kind == "rpc-error" {
		return rsResponse(`{"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"upstream"}}`), nil
	}
	if f.kind == "forbidden" {
		return &http.Response{StatusCode: http.StatusForbidden, Body: io.NopCloser(strings.NewReader("forbidden")), Header: make(http.Header)}, nil
	}
	if cat == "chain" {
		chain := "0x1"
		if f.kind == "chain" {
			chain = "0x2"
		}
		return rsResponse(fmt.Sprintf(`{"jsonrpc":"2.0","id":1,"result":%q}`, chain)), nil
	}
	if cat == "genesis" || cat == "genesis-hash" {
		hash := rsGenesis
		if f.kind == "genesis" {
			hash = rsHash
		}
		return rsResponse(fmt.Sprintf(`{"jsonrpc":"2.0","id":1,"result":{"number":"0x0","hash":%q}}`, hash)), nil
	}
	if cat == "block" {
		if f.kind == "missing-hash" {
			return rsResponse(`{"jsonrpc":"2.0","id":1,"error":{"code":3,"message":"block not found"}}`), nil
		}
		number, hash := "0x64", rsHash
		if f.kind == "behind" {
			number = "0x63"
		}
		if f.kind == "fork" {
			hash = rsForkHash
		}
		return rsResponse(fmt.Sprintf(`{"jsonrpc":"2.0","id":1,"result":{"number":%q,"hash":%q,"parentHash":%q}}`, number, hash, rsParent)), nil
	}
	if cat == "balance" && f.kind == "missing-hash" {
		return rsResponse(`{"jsonrpc":"2.0","id":1,"error":{"code":3,"message":"block not found: hash ` + rsHash + `"}}`), nil
	}
	return rsResponse(`{"jsonrpc":"2.0","id":1,"result":"0x1"}`), nil
}

func rsMakeTable(urls []string, r *rand.Rand) rsTable {
	t := make(rsTable, len(urls))
	cats := []string{"chain", "genesis", "genesis-hash", "block", "balance"}
	for _, u := range urls {
		t[u] = make(map[string][]rsFault, len(cats))
		for _, cat := range cats {
			t[u][cat] = make([]rsFault, 12)
			for i := range t[u][cat] {
				kind := "ok"
				if r.Intn(100) >= 55 {
					// Timeout faults are deliberately sparse because they wait for
					// the real attempt context.  The other faults remain uniformly
					// represented in the random table.
					if r.Intn(1000) == 0 {
						kind = "timeout"
					} else {
						kind = rsFaultKinds[2+r.Intn(len(rsFaultKinds)-2)]
					}
				}
				f := rsFault{kind: kind}
				switch kind {
				case "retry30":
					f.retry = "30"
				case "retry-date":
					f.retry = time.Now().Add(40 * time.Second).UTC().Format(http.TimeFormat)
				case "retry-bad":
					f.retry = "bad"
				case "retry-zero":
					f.retry = "0"
				case "retry-long":
					f.retry = "3600"
				case "retry-none":
					f.retry = ""
				}
				t[u][cat][i] = f
			}
		}
	}
	// Rare random scenarios ensure that the state machine exercises the
	// all-cooled and all-quarantined branches without tying a response to an
	// action or copying an observed response into the model.
	mode := r.Intn(100)
	if mode == 0 {
		for _, u := range urls {
			t[u]["block"][0] = rsFault{kind: "retry30", retry: "30"}
		}
	}
	if mode == 1 {
		for _, u := range urls {
			t[u]["chain"][0] = rsFault{kind: "chain"}
		}
	}
	if mode >= 2 && mode <= 10 && len(urls) > 1 {
		// A random failover scenario creates observable successful source
		// switching for both ordinary and validated block reads.
		t[urls[0]]["block"][0] = rsFault{kind: "503"}
		t[urls[1]]["block"][0] = rsFault{kind: "ok"}
	}
	return t
}

type rsProvider struct {
	quarantined, verified, cooling       bool
	attempts, failures, budgetRejections uint64
	last                                 ErrorClass
}
type rsModel struct{ p map[string]*rsProvider }

func newRSModel(urls []string) *rsModel {
	m := &rsModel{p: make(map[string]*rsProvider, len(urls))}
	for _, u := range urls {
		m.p[u] = &rsProvider{}
	}
	return m
}

func rsClass(kind string) ErrorClass {
	switch kind {
	case "timeout":
		return Transient
	case "connect", "503", "rpc-error":
		return Transient
	case "429", "retry30", "retry-date", "retry-bad", "retry-zero", "retry-long", "retry-none":
		return RateLimited
	case "null", "missing-hash":
		return Unavailable
	case "forbidden":
		return AccessDenied
	case "behind", "fork", "bad-json", "oversize":
		return InvalidResponse
	case "chain", "genesis":
		return IdentityMismatch
	default:
		return InvalidResponse
	}
}

func rsRetry(kind string) bool {
	c := rsClass(kind)
	return c == Transient || c == RateLimited
}

func rsCoolingFault(f rsFault) bool {
	return f.kind == "retry30" || f.kind == "retry-date" || f.kind == "retry-long"
}

func rsErrorCode(kind string) string {
	switch kind {
	case "timeout":
		return ErrAttemptTimeout.Error()
	case "cancel":
		return context.Canceled.Error()
	case "connect":
		return "RPC_NETWORK"
	case "429", "retry30", "retry-date", "retry-bad", "retry-zero", "retry-long", "retry-none":
		return "RPC_HTTP_429"
	case "503":
		return "RPC_HTTP_503"
	case "bad-json":
		return "RPC_INVALID_ENVELOPE"
	case "oversize":
		return "RPC_RESPONSE_LIMIT"
	case "rpc-error":
		return "RPC_ERROR_-32603"
	case "null":
		return "RPC_NULL_RESULT"
	case "missing-hash":
		return "RPC_ERROR_3"
	case "forbidden":
		return "RPC_HTTP_403"
	case "behind":
		return ErrBlockHeightMismatch.Error()
	case "chain":
		return "RPC_WRONG_CHAIN"
	case "genesis":
		return "RPC_WRONG_GENESIS"
	default:
		return "RPC_INVALID_RESPONSE"
	}
}

type rsOutcome struct {
	ok    bool
	class ErrorClass
	code  string
}

func rsTransportFailure(cat, kind string) bool {
	switch kind {
	case "timeout", "connect", "429", "retry30", "retry-date", "retry-bad", "retry-zero", "retry-long", "retry-none", "503", "bad-json", "rpc-error", "oversize", "null", "forbidden":
		return true
	case "missing-hash":
		return cat == "balance" || cat == "block"
	default:
		return false
	}
}

func rsCancelAfterResponse(kind string) bool {
	return kind == "503" || kind == "429" || strings.HasPrefix(kind, "retry")
}

// rsAttempt mirrors policy.go's attemptValidated.  It does not call
// Classify, Client selection, or any quarantine helper.
func (m *rsModel) rsAttempt(url, cat string, f rsFault, validated, canceled bool) rsOutcome {
	p := m.p[url]
	if p.cooling {
		return rsOutcome{class: BudgetExceeded, code: "RPC_HTTP_RETRY_AFTER"}
	}
	p.attempts++
	if canceled {
		if rsCoolingFault(f) {
			p.cooling = true
		}
		return rsOutcome{class: Canceled, code: context.Canceled.Error()}
	}
	kind := f.kind
	if kind == "cancel" {
		kind = "connect"
	}
	var class ErrorClass
	var code string
	ok := true
	if cat == "block" && kind == "behind" {
		ok, class, code = false, InvalidResponse, ErrBlockHeightMismatch.Error()
	} else if cat == "block" && validated && kind == "fork" {
		ok, class, code = false, InvalidResponse, "model validation failure"
	} else if (cat == "balance" || cat == "block") && kind == "missing-hash" {
		ok, class, code = false, Unavailable, "RPC_ERROR_3"
	} else if rsTransportFailure(cat, kind) {
		ok, class, code = false, rsClass(kind), rsErrorCode(kind)
	}
	if ok {
		p.last = ""
		return rsOutcome{ok: true}
	}
	p.last = class
	p.failures++
	if rsCoolingFault(f) {
		p.cooling = true
	}
	return rsOutcome{class: class, code: code}
}

func rsFaultAt(table rsTable, url, cat string, n int) rsFault {
	fs := table[url][cat]
	if len(fs) == 0 {
		return rsFault{kind: "ok"}
	}
	return fs[n%len(fs)]
}

func (m *rsModel) call(urls []string, table rsTable, cat string, max int, validated bool, cancelAt int, cancelBackoff bool) (events []rsEvent, provider, value, code string, class ErrorClass) {
	eligible := false
	for _, u := range urls {
		if !m.p[u].quarantined {
			eligible = true
			break
		}
	}
	if !eligible {
		return nil, "", "", "NO_HEALTHY_PROVIDER", Unavailable
	}
	localAttempts := 0
	disabled := make(map[string]bool, len(urls))
	indices := make(map[string]int, len(urls))
	lastCode, lastClass, lastProvider := "", ErrorClass(""), ""
	for localAttempts < max {
		retryRound := false
		for _, u := range urls {
			p := m.p[u]
			if disabled[u] || p.quarantined || localAttempts >= max {
				continue
			}
			if p.cooling {
				disabled[u] = true
				if lastCode == "" {
					lastCode, lastClass, lastProvider = "RPC_HTTP_RETRY_AFTER", BudgetExceeded, u
				}
				continue
			}
			f := rsFaultAt(table, u, cat, indices[u])
			indices[u]++
			events = append(events, rsEvent{url: u, category: cat, fault: f.kind})
			cancel := cancelAt > 0 && len(events) == cancelAt
			if f.kind == "cancel" && cancelAt > 0 {
				cancel = true
			}
			if cancelBackoff && (rsRetry(f.kind) || f.kind == "cancel") {
				if !rsCancelAfterResponse(f.kind) {
					cancel = false
				}
			}
			if cancelBackoff && rsCancelAfterResponse(f.kind) {
				cancel = true
			}
			if cancelBackoff && f.kind == "cancel" {
				cancel = true
			}
			o := m.rsAttempt(u, cat, f, validated, cancel)
			if cancel && !cancelBackoff && rsCoolingFault(f) {
				m.p[u].cooling = false
			}
			localAttempts++
			lastCode, lastClass, lastProvider = o.code, o.class, u
			if cancel && cancelBackoff && rsCancelAfterResponse(f.kind) && localAttempts >= max {
				// The response was classified before the caller cancellation
				// became visible.  At the global attempt limit there is no next
				// pre-cancelled attempt or backoff, so callWithProvider returns
				// the original HTTP error while health remains unchanged.
				lastCode, lastClass = rsErrorCode(f.kind), rsClass(f.kind)
				continue
			}
			if cancel {
				if cancelBackoff && f.kind != "cancel" {
					for i, current := range urls {
						if current != u {
							continue
						}
						for _, next := range urls[i+1:] {
							if !m.p[next].quarantined && !disabled[next] {
								return events, next, "", context.Canceled.Error(), Canceled
							}
						}
					}
				}
				return events, u, "", context.Canceled.Error(), Canceled
			}
			if o.ok {
				if cat == "block" {
					if f.kind == "fork" {
						return events, u, rsForkHash, "", ""
					}
					return events, u, rsHash, "", ""
				}
				return events, u, "0x1", "", ""
			}
			if o.class == Canceled || o.class == Deadline {
				return events, u, "", o.code, o.class
			}
			if o.class == Transient || o.class == RateLimited {
				retryRound = true
				if cancelBackoff && rsCancelAfterResponse(f.kind) {
					return events, u, "", context.Canceled.Error(), Canceled
				}
				continue
			}
			disabled[u] = true
		}
		if !retryRound || localAttempts >= max {
			break
		}
	}
	if lastCode == "" {
		return events, lastProvider, "", "NO_HEALTHY_PROVIDER", Unavailable
	}
	return events, lastProvider, "", lastCode, lastClass
}

// readIdentity models one readIdentity call, including its own retry loop.
func (m *rsModel) readIdentity(url, cat string, table rsTable, max, eventOffset, cancelAt int) (events []rsEvent, out rsOutcome, mismatch bool, canceled bool) {
	for attempt := 0; attempt < max; attempt++ {
		p := m.p[url]
		if p.cooling {
			return events, rsOutcome{class: BudgetExceeded, code: "RPC_HTTP_RETRY_AFTER"}, false, false
		}
		f := rsFaultAt(table, url, cat, attempt)
		events = append(events, rsEvent{url: url, category: cat, fault: f.kind})
		cancel := cancelAt > 0 && eventOffset+len(events) == cancelAt
		if f.kind == "cancel" && cancelAt > 0 {
			cancel = true
		}
		o := m.rsAttempt(url, cat, f, false, cancel)
		if cancel && rsCoolingFault(f) {
			m.p[url].cooling = false
		}
		if cancel {
			return events, o, false, true
		}
		if o.ok {
			if cat == "chain" && f.kind == "chain" {
				return events, rsOutcome{class: IdentityMismatch, code: "RPC_WRONG_CHAIN"}, true, false
			}
			if (cat == "genesis" || cat == "genesis-hash") && f.kind == "genesis" {
				return events, rsOutcome{class: IdentityMismatch, code: "RPC_WRONG_GENESIS"}, true, false
			}
			return events, o, false, false
		}
		if o.class == Transient || o.class == RateLimited {
			continue
		}
		return events, o, false, false
	}
	return events, rsOutcome{class: m.p[url].last, code: rsErrorCode("rpc-error")}, false, false
}

func (m *rsModel) identity(urls []string, table rsTable, max int, refresh bool, cancelAt int) (events []rsEvent, code string, class ErrorClass, verified int) {
	eventCount := 0
	var lastClass ErrorClass = Unavailable
	processed := 0
	for _, u := range urls {
		p := m.p[u]
		if refresh && (!p.quarantined || p.last == IdentityMismatch) {
			continue
		}
		processed++
		endpointMismatch := false
		var endpoint rsOutcome
		chainEvents, chain, chainMismatch, canceled := m.readIdentity(u, "chain", table, max, eventCount, cancelAt)
		events = append(events, chainEvents...)
		eventCount += len(chainEvents)
		if canceled {
			return events, context.Canceled.Error(), Canceled, verified
		}
		if chainMismatch {
			endpoint = chain
			endpointMismatch = true
		} else if chain.class == "" && chain.ok {
			genEvents, gen, genMismatch, genCanceled := m.readIdentity(u, "genesis", table, max, eventCount, cancelAt)
			events = append(events, genEvents...)
			eventCount += len(genEvents)
			if genCanceled {
				return events, context.Canceled.Error(), Canceled, verified
			}
			if genMismatch {
				endpoint, endpointMismatch = gen, true
			} else if gen.class == AccessDenied {
				// VerifyEVMGenesis falls back to the configured hash after 403.
				hashEvents, hash, hashMismatch, hashCanceled := m.readIdentity(u, "genesis-hash", table, max, eventCount, cancelAt)
				events = append(events, hashEvents...)
				eventCount += len(hashEvents)
				if hashCanceled {
					return events, context.Canceled.Error(), Canceled, verified
				}
				if hashMismatch {
					endpoint, endpointMismatch = hash, true
				} else {
					endpoint = hash
				}
			} else {
				endpoint = gen
			}
		} else {
			endpoint = chain
		}
		if endpointMismatch {
			p.last = IdentityMismatch
			p.failures++
			p.quarantined = true
			lastClass = IdentityMismatch
			continue
		}
		if endpoint.class == "" && endpoint.ok {
			p.quarantined, p.verified, p.last = false, true, ""
			verified++
			continue
		}
		lastClass = endpoint.class
		if endpoint.class == BudgetExceeded {
			if !p.quarantined && p.verified {
				// A locally throttled, previously qualified endpoint retains its
				// identity observation and remains eligible.
				p.quarantined = false
			} else {
				p.quarantined = true
				p.last = BudgetExceeded
			}
		} else {
			p.quarantined = true
		}
	}
	if processed == 0 {
		return events, "", "", 0
	}
	if verified == 0 {
		return events, "RPC_IDENTITY_NO_HEALTHY_PROVIDER", lastClass, 0
	}
	return events, "", "", verified
}

func (m *rsModel) confirm(urls []string, table rsTable, cancelAt int) (events []rsEvent, code string) {
	confirmed := 0
	deferred := false
	for _, u := range urls {
		p := m.p[u]
		if p.quarantined {
			continue
		}
		if p.cooling {
			deferred = true
			continue
		}
		f := rsFaultAt(table, u, "block", 0)
		events = append(events, rsEvent{url: u, category: "block", fault: f.kind})
		cancel := cancelAt > 0 && len(events) == cancelAt
		if f.kind == "cancel" && cancelAt > 0 {
			cancel = true
		}
		o := m.rsAttempt(u, "block", f, false, cancel)
		if cancel && rsCoolingFault(f) {
			m.p[u].cooling = false
		}
		if cancel {
			return events, context.Canceled.Error()
		}
		if f.kind == "behind" {
			return events, "FORK_PROVIDER_DISAGREEMENT"
		}
		if o.ok {
			if f.kind == "fork" {
				return events, "FORK_PROVIDER_DISAGREEMENT"
			}
			confirmed++
			continue
		}
		if rsCoolingFault(f) {
			deferred = true
			continue
		}
		return events, "FORK_CONFIRMATION_UNAVAILABLE"
	}
	if confirmed >= 2 {
		return events, ""
	}
	if deferred {
		return events, "FORK_CONFIRMATION_UNAVAILABLE"
	}
	return events, "FORK_INDEPENDENT_PROVIDER_REQUIRED"
}

func rsActualClass(err error) ErrorClass {
	if err == nil {
		return ""
	}
	if errors.Is(err, context.Canceled) {
		return Canceled
	}
	if errors.Is(err, context.DeadlineExceeded) {
		return Deadline
	}
	var ce *CallError
	if errors.As(err, &ce) {
		return ce.Class
	}
	s := err.Error()
	switch {
	case s == "FORK_PROVIDER_DISAGREEMENT":
		return InvalidResponse
	case s == "FORK_CONFIRMATION_UNAVAILABLE", s == "FORK_INDEPENDENT_PROVIDER_REQUIRED", strings.Contains(s, "NO_HEALTHY"):
		return Unavailable
	case strings.Contains(s, "RETRY_AFTER"), strings.Contains(s, "RATE_BUDGET"):
		return BudgetExceeded
	case strings.Contains(s, "429"):
		return RateLimited
	case strings.Contains(s, "503"), strings.Contains(s, "NETWORK"), strings.Contains(s, "-32603"):
		return Transient
	case strings.Contains(s, "WRONG_CHAIN"), strings.Contains(s, "WRONG_GENESIS"):
		return IdentityMismatch
	default:
		return InvalidResponse
	}
}

func rsCompareEvents(t *testing.T, seed int64, step int, action string, got, want []rsEvent, table rsTable, cancelAt int) {
	t.Helper()
	if len(got) != len(want) {
		t.Fatalf("seed=%x step=%d action=%s cancelAt=%d requests=%v want=%v table=%v", seed, step, action, cancelAt, got, want, table)
	}
	for i := range got {
		if got[i] != want[i] {
			t.Fatalf("seed=%x step=%d action=%s cancelAt=%d request[%d]=%v want=%v gotAll=%v wantAll=%v table=%v", seed, step, action, cancelAt, i, got[i], want[i], got, want, table)
		}
	}
}

func rsCompareState(t *testing.T, seed int64, step int, action string, c *Client, m *rsModel, urls []string, events []rsEvent) {
	t.Helper()
	for _, u := range urls {
		var observed ProviderObservation
		found := false
		for _, x := range c.Providers() {
			if x.ID == endpointID(u) {
				observed, found = x, true
				break
			}
		}
		if !found {
			t.Fatalf("seed=%x step=%d action=%s missing provider=%s", seed, step, action, u)
		}
		p := m.p[u]
		if observed.Quarantined != p.quarantined || observed.Attempts != p.attempts || observed.Failures != p.failures || observed.LastClass != p.last || observed.BudgetRejections != p.budgetRejections {
			t.Fatalf("seed=%x step=%d action=%s url=%s observed={q:%v attempts:%d failures:%d last:%s budget:%d} model={q:%v attempts:%d failures:%d last:%s budget:%d} events=%v", seed, step, action, u, observed.Quarantined, observed.Attempts, observed.Failures, observed.LastClass, observed.BudgetRejections, p.quarantined, p.attempts, p.failures, p.last, p.budgetRejections, events)
		}
		observedVerified := c.state(u).verifiedChain == "evm:1" && strings.EqualFold(c.state(u).verifiedGenesis, rsGenesis)
		if observedVerified != p.verified {
			t.Fatalf("seed=%x step=%d action=%s url=%s verified=%v model=%v", seed, step, action, u, observedVerified, p.verified)
		}
		observedCooling := c.state(u).budget.cooling(time.Now())
		if observedCooling != p.cooling {
			t.Fatalf("seed=%x step=%d action=%s url=%s cooling=%v model=%v", seed, step, action, u, observedCooling, p.cooling)
		}
		deadline := c.state(u).budget.cooldownDeadline()
		if p.cooling && !deadline.After(time.Now()) {
			t.Fatalf("seed=%x step=%d action=%s url=%s model cooling without a live production deadline: %s", seed, step, action, u, deadline)
		}
		if !p.cooling && deadline.After(time.Now()) {
			t.Fatalf("seed=%x step=%d action=%s url=%s production cooled while model is clear: %s", seed, step, action, u, deadline)
		}
		if deadline.After(time.Now().Add(61 * time.Second)) {
			t.Fatalf("seed=%x step=%d action=%s url=%s retry-after exceeds production cap: %s", seed, step, action, u, deadline)
		}
	}
}

func rsErrCode(err error) string {
	if err == nil {
		return ""
	}
	return err.Error()
}

func TestRandomSourcesIndependentModel(t *testing.T) {
	seeds := []int64{0x51a7, 0x91d3, 0xc0de, 0xfeed}
	actions := []string{"call", "validated", "identity", "refresh", "confirm", "cancel-call", "cancel-identity", "cancel-confirm", "cancel-backoff", "cancel-before", "advance"}
	allFaults := make(map[string]int)
	allActions := make(map[string]int)
	coverage := map[string]int{}
	for _, seed := range seeds {
		t.Run(fmt.Sprintf("seed-%x", seed), func(t *testing.T) {
			r := rand.New(rand.NewSource(seed))
			n := 2 + r.Intn(3)
			urls := []string{"https://a.invalid", "https://b.invalid", "https://c.invalid", "https://d.invalid"}[:n]
			c := New(urls, 2*time.Second, 4096)
			tr := &rsTransport{counts: make(map[string]int), faults: make(map[string]int)}
			c.HTTP.Transport = tr
			if err := c.SetPolicy(Policy{MaxAttempts: 3, BaseBackoff: 100 * time.Microsecond, MaxBackoff: 100 * time.Microsecond, AttemptTimeout: 100 * time.Millisecond}); err != nil {
				t.Fatal(err)
			}
			m := newRSModel(urls)
			lastAdvance := time.Now()
			withoutAdvance := 0
			counts := make(map[string]int)
			for step := 0; step < 2500; step++ {
				action := actions[r.Intn(len(actions))]
				withoutAdvance++
				if withoutAdvance >= 50 {
					action = "advance"
				}
				counts[action]++
				allActions[action]++
				table := rsMakeTable(urls, r)
				tr.table, tr.counts, tr.events, tr.requests = table, make(map[string]int), nil, 0
				tr.cancelAt, tr.cancel, tr.cancelAfterResponse = 0, nil, false
				if action == "advance" {
					for _, u := range urls {
						// The advance action is the one permitted production-state
						// write.  It represents a clock jump past every deadline.
						c.state(u).budget.mu.Lock()
						c.state(u).budget.retryAfter = time.Time{}
						c.state(u).budget.mu.Unlock()
						m.p[u].cooling = false
					}
					if elapsed := time.Since(lastAdvance); elapsed >= 25*time.Second {
						t.Fatalf("seed=%x step=%d advance interval=%s", seed, step, elapsed)
					}
					lastAdvance = time.Now()
					withoutAdvance = 0
					rsCompareState(t, seed, step, action, c, m, urls, tr.events)
					continue
				}
				cancelAt := 0
				if action == "cancel-call" || action == "cancel-identity" || action == "cancel-confirm" {
					cancelAt = 1 + r.Intn(3)
				}
				var ctx context.Context = context.Background()
				var cancel context.CancelFunc
				if cancelAt > 0 || action == "cancel-backoff" {
					ctx, cancel = context.WithCancel(context.Background())
					tr.cancel = cancel
					tr.cancelAt = cancelAt
				}
				var wantEvents []rsEvent
				var wantProvider, wantValue, wantCode string
				var wantClass ErrorClass
				var gotProvider string
				var err error
				var gotValue string
				var refreshGot bool
				var wantIdentityVerified int
				beforeQ := make(map[string]bool, len(urls))
				beforeVerified := make(map[string]bool, len(urls))
				beforeLast := make(map[string]ErrorClass, len(urls))
				for _, u := range urls {
					beforeQ[u] = m.p[u].quarantined
					beforeVerified[u] = m.p[u].verified
					beforeLast[u] = m.p[u].last
				}
				switch action {
				case "call", "validated":
					validated := action == "validated"
					wantEvents, wantProvider, wantValue, wantCode, wantClass = m.call(urls, table, "block", 3, validated, 0, false)
					var out struct {
						Number string `json:"number"`
						Hash   string `json:"hash"`
					}
					if validated {
						gotProvider, err = CallValidated(ctx, c, "eth_getBlockByNumber", []any{"0x64", false}, &out, func(b *struct {
							Number string `json:"number"`
							Hash   string `json:"hash"`
						}) error {
							if b.Number != "0x64" || b.Hash != rsHash {
								return errors.New("model validation failure")
							}
							return nil
						})
					} else {
						gotProvider, err = c.CallWithProvider(ctx, "eth_getBlockByNumber", []any{"0x64", false}, &out)
					}
					if err == nil {
						gotValue = out.Hash
					}
				case "cancel-call":
					wantEvents, wantProvider, wantValue, wantCode, wantClass = m.call(urls, table, "balance", 3, false, cancelAt, false)
					var out string
					gotProvider, err = c.CallWithProvider(ctx, "eth_getBalance", []any{"0x1"}, &out)
					gotValue = out
				case "cancel-backoff":
					tr.cancelAfterResponse = true
					wantEvents, wantProvider, wantValue, wantCode, wantClass = m.call(urls, table, "balance", 3, false, 0, true)
					var out string
					gotProvider, err = c.CallWithProvider(ctx, "eth_getBalance", []any{"0x1"}, &out)
					gotValue = out
				case "cancel-before":
					ctx, cancel = context.WithCancel(context.Background())
					cancel()
					var out string
					gotProvider, err = c.CallWithProvider(ctx, "eth_getBalance", []any{"0x1"}, &out)
					wantCode, wantClass = context.Canceled.Error(), Canceled
				case "identity", "refresh", "cancel-identity":
					wantEvents, wantCode, wantClass, wantIdentityVerified = m.identity(urls, table, 3, action == "refresh", cancelAt)
					if action == "refresh" && wantCode == "RPC_IDENTITY_NO_HEALTHY_PROVIDER" {
						wantCode, wantClass = "", ""
					}
					if action == "identity" || action == "cancel-identity" {
						err = c.VerifyEVM(ctx, "evm:1", rsGenesis)
					} else {
						refreshGot, err = c.RefreshEVMQuarantined(ctx, "evm:1", rsGenesis)
					}
				case "confirm", "cancel-confirm":
					wantEvents, wantCode = m.confirm(urls, table, cancelAt)
					switch wantCode {
					case context.Canceled.Error():
						wantClass = Canceled
					case "FORK_PROVIDER_DISAGREEMENT":
						wantClass = InvalidResponse
					case "FORK_CONFIRMATION_UNAVAILABLE", "FORK_INDEPENDENT_PROVIDER_REQUIRED":
						wantClass = Unavailable
					}
					err = c.ConfirmEVMBlock(ctx, 100, rsHash, rsParent)
				}
				gotEvents := tr.events
				rsCompareEvents(t, seed, step, action, gotEvents, wantEvents, table, cancelAt)
				gotCode := rsErrCode(err)
				gotClass := rsActualClass(err)
				if action == "call" || action == "validated" || action == "cancel-call" || action == "cancel-backoff" {
					if gotProvider != endpointID(wantProvider) && !(wantProvider == "" && gotProvider == "") {
						t.Fatalf("seed=%x step=%d action=%s provider=%q want=%q events=%v", seed, step, action, gotProvider, endpointID(wantProvider), gotEvents)
					}
					if gotValue != wantValue {
						t.Fatalf("seed=%x step=%d action=%s value=%q want=%q events=%v wantEvents=%v", seed, step, action, gotValue, wantValue, gotEvents, wantEvents)
					}
				}
				if gotCode != wantCode || gotClass != wantClass {
					t.Fatalf("seed=%x step=%d action=%s err=%q class=%s wantErr=%q wantClass=%s events=%v", seed, step, action, gotCode, gotClass, wantCode, wantClass, gotEvents)
				}
				if action == "refresh" {
					if refreshGot != (wantIdentityVerified > 0) {
						t.Fatalf("seed=%x step=%d refresh=%v want=%v", seed, step, refreshGot, wantIdentityVerified > 0)
					}
				}
				for _, u := range urls {
					if beforeQ[u] && !m.p[u].quarantined && action == "identity" {
						coverage["verify-recovered"]++
					}
					if beforeQ[u] && !m.p[u].quarantined && action == "refresh" {
						coverage["refresh-recovered"]++
					}
					if beforeVerified[u] && !beforeQ[u] && !m.p[u].quarantined && m.p[u].cooling {
						for _, e := range wantEvents {
							if e.url == u && (e.fault == "retry30" || e.fault == "retry-date" || e.fault == "retry-long") {
								coverage["verified-rate-retain"]++
							}
						}
					}
				}
				if action == "call" && wantProvider != "" && len(wantEvents) > 1 {
					coverage["call-switch"]++
				}
				if action == "validated" && wantProvider != "" && len(wantEvents) > 1 && wantEvents[0].fault != "ok" {
					coverage["validated-switch"]++
				}
				if action == "identity" || action == "refresh" || action == "cancel-identity" {
					for _, e := range wantEvents {
						if e.fault == "chain" || e.fault == "genesis" {
							coverage["identity-mismatch"]++
						}
						if e.category == "chain" && e.fault == "chain" {
							coverage["wrong-chain-quarantine"]++
						}
					}
				}
				if action == "refresh" {
					for _, u := range urls {
						if beforeQ[u] && beforeLast[u] == IdentityMismatch {
							coverage["refresh-skip-mismatch"]++
							for _, e := range wantEvents {
								if e.url == u {
									t.Fatalf("seed=%x step=%d refresh probed IdentityMismatch source=%s events=%v", seed, step, u, wantEvents)
								}
							}
						}
					}
				}
				if action == "confirm" || action == "cancel-confirm" {
					coverage["confirm-"+wantCode]++
				}
				if wantClass == Canceled {
					coverage["cancel"]++
				}
				allQ, allCooling := true, true
				for _, u := range urls {
					allQ = allQ && m.p[u].quarantined
					allCooling = allCooling && m.p[u].cooling
				}
				if allQ {
					coverage["all-quarantined"]++
				}
				if allCooling {
					coverage["all-cooling"]++
				}
				allFaultsLocal := tr.faults
				for f, n := range allFaultsLocal {
					allFaults[f] += n
				}
				rsCompareState(t, seed, step, action, c, m, urls, tr.events)
			}
			for a, n := range counts {
				if n < 50 {
					t.Fatalf("seed=%x action=%s count=%d", seed, a, n)
				}
			}
		})
	}
	for _, f := range rsFaultKinds {
		if allFaults[f] < 50 {
			t.Fatalf("fault=%s count=%d", f, allFaults[f])
		}
	}
	for _, a := range []string{"call", "validated", "identity", "refresh", "confirm", "cancel-call", "cancel-identity", "cancel-confirm", "cancel-backoff", "cancel-before", "advance"} {
		if allActions[a] < 50 {
			t.Fatalf("action=%s count=%d", a, allActions[a])
		}
	}
	for _, k := range []string{"call-switch", "validated-switch", "verify-recovered", "refresh-recovered", "verified-rate-retain", "identity-mismatch", "wrong-chain-quarantine", "refresh-skip-mismatch", "cancel", "all-quarantined", "all-cooling"} {
		if coverage[k] < 50 {
			t.Fatalf("coverage=%s count=%d", k, coverage[k])
		}
	}
	for _, k := range []string{"FORK_PROVIDER_DISAGREEMENT", "FORK_CONFIRMATION_UNAVAILABLE", "FORK_INDEPENDENT_PROVIDER_REQUIRED", ""} {
		if coverage["confirm-"+k] < 50 {
			t.Fatalf("confirm code=%q count=%d", k, coverage["confirm-"+k])
		}
	}
}

func TestRandomSourcesCallerCancellationPreservesHealth(t *testing.T) {
	c := New([]string{"https://cancel-health.invalid"}, time.Second, 512)
	ctx, cancel := context.WithCancel(context.Background())
	c.HTTP.Transport = failureTransport(func(r *http.Request) (*http.Response, error) { cancel(); return nil, r.Context().Err() })
	var out string
	if err := c.Call(ctx, "eth_getBalance", []any{"0x1"}, &out); !errors.Is(err, context.Canceled) {
		t.Fatalf("got %v", err)
	}
	p := c.Providers()[0]
	if p.Failures != 0 || p.LastClass != "" {
		t.Fatalf("health changed: %+v", p)
	}
}
