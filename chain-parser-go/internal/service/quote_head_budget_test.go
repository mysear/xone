package service

import (
	"context"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
)

func TestQuoteHeadBudgetCancelsRPC(t *testing.T) {
	for _, tc := range []struct {
		name     string
		configMS uint64
		budget   string
		want     time.Duration
	}{
		{"caller", 2000, "250", 250 * time.Millisecond},
		{"configuration", 25, "100", 25 * time.Millisecond},
	} {
		t.Run(tc.name, func(t *testing.T) {
			cfg := startupIsolationConfig(t)
			cfg.Config.Journal.TimeoutMS = tc.configMS
			chain := cfg.Config.Chains[0]
			s, err := New(cfg)
			if err != nil {
				t.Fatal(err)
			}
			defer s.Close()
			snapshot, err := testSnapshotSource(t)(context.Background(), chain)
			if err != nil {
				t.Fatal(err)
			}
			if err := s.stores[chain.Key].InstallBaseline(snapshot); err != nil {
				t.Fatal(err)
			}
			bank := snapshot.Reference.Block
			client := s.adapters[chain.Key].Client
			var canceled error
			var deadline time.Time
			slow := true
			client.HTTP.Transport = runtimeTestTransport(func(r *http.Request) (*http.Response, error) {
				defer r.Body.Close()
				if slow {
					deadline, _ = r.Context().Deadline()
					select {
					case <-r.Context().Done():
						canceled = r.Context().Err()
						return nil, canceled
					case <-time.After(1500 * time.Millisecond):
					}
				}
				body := fmt.Sprintf(`{"jsonrpc":"2.0","id":1,"result":{"number":"0x%x","hash":%q,"parentHash":%q,"timestamp":"0x%x","transactions":[],"receiptsRoot":"0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421"}}`, bank.Number, bank.Hash, bank.ParentHash, bank.TimestampMS/1000)
				return &http.Response{StatusCode: http.StatusOK, Body: io.NopCloser(strings.NewReader(body))}, nil
			})
			handler := s.Handler()
			read := func() *httptest.ResponseRecorder {
				req := httptest.NewRequest("GET", "/internal/chains/"+chain.Key+"/quote-head", nil)
				req.Header.Set("x-xone-head-budget-ms", tc.budget)
				w := httptest.NewRecorder()
				handler.ServeHTTP(w, req)
				return w
			}
			before := client.Providers()[0]
			start := time.Now()
			w := read()
			elapsed := time.Since(start)
			wantCanceled := tc.name == "caller"
			if w.Code != http.StatusServiceUnavailable || strings.TrimSpace(w.Body.String()) != "QUOTE_HEAD_UNAVAILABLE" || (wantCanceled && canceled != context.Canceled) {
				t.Fatalf("status=%d body=%s canceled=%v elapsed=%v", w.Code, w.Body, canceled, elapsed)
			}
			if elapsed < tc.want-time.Millisecond || elapsed > tc.want+70*time.Millisecond || deadline.IsZero() || deadline.Sub(start) < tc.want-time.Millisecond || deadline.Sub(start) > tc.want+20*time.Millisecond {
				t.Fatalf("elapsed=%v RPC deadline=%v want=%v", elapsed, deadline.Sub(start), tc.want)
			}
			after := client.Providers()[0]
			if after.Attempts != before.Attempts+1 || after.Quarantined != before.Quarantined || (wantCanceled && (after.Failures != before.Failures || after.LastClass != before.LastClass)) {
				t.Fatalf("before=%+v after=%+v", before, after)
			}
			slow = false
			if w := read(); w.Code != http.StatusOK {
				t.Fatal(w.Code, w.Body)
			}
		})
	}
}

func TestQuoteHeadBudgetHeaderValidation(t *testing.T) {
	for _, value := range []string{"", "0", "-1", "+1", "01", "60001", "100000", "18446744073709551616", "2.5"} {
		headers := http.Header{}
		headers.Set("x-xone-head-budget-ms", value)
		if _, ok := quoteHeadBudget(headers); ok {
			t.Fatalf("accepted invalid budget %q", value)
		}
	}
	for _, value := range []string{"1", "50", "100", "101", "250", "999", "5000", "60000"} {
		headers := http.Header{}
		headers.Set("x-xone-head-budget-ms", value)
		if budget, ok := quoteHeadBudget(headers); !ok || budget != time.Duration(mustParseUint(value))*time.Millisecond {
			t.Fatalf("rejected valid budget %q", value)
		}
	}
	headers := http.Header{}
	headers.Add("x-xone-head-budget-ms", "50")
	headers.Add("x-xone-head-budget-ms", "50")
	if _, ok := quoteHeadBudget(headers); ok {
		t.Fatal("accepted repeated budget")
	}
}

func TestQuoteHeadBudgetDeterministicCorpus(t *testing.T) {
	corpus := make([]string, 0, 220)
	for i := uint64(0); i < 120; i++ {
		corpus = append(corpus, fmt.Sprintf("%d", (i*499)%60000+1))
	}
	for i := uint64(0); i < 80; i++ {
		switch i % 8 {
		case 0:
			corpus = append(corpus, "")
		case 1:
			corpus = append(corpus, "0")
		case 2:
			corpus = append(corpus, fmt.Sprintf("0%d", i))
		case 3:
			corpus = append(corpus, fmt.Sprintf("-%d", i))
		case 4:
			corpus = append(corpus, fmt.Sprintf("+%d", i))
		case 5:
			corpus = append(corpus, fmt.Sprintf(" %d ", i))
		case 6:
			corpus = append(corpus, fmt.Sprintf("%dx", i))
		default:
			corpus = append(corpus, fmt.Sprintf("%d", 60001+i))
		}
	}
	for i := 0; i < 20; i++ {
		corpus = append(corpus, fmt.Sprintf("999999999999999999999999%d", i))
	}
	if len(corpus) < 200 {
		t.Fatal(len(corpus))
	}
	for _, raw := range corpus {
		headers := http.Header{}
		headers.Set("x-xone-head-budget-ms", raw)
		expected, valid := uint64(0), raw != "" && len(raw) <= 5 && (len(raw) == 1 || raw[0] != '0')
		for i := 0; valid && i < len(raw); i++ {
			if raw[i] < '0' || raw[i] > '9' {
				valid = false
			} else {
				expected = expected*10 + uint64(raw[i]-'0')
			}
		}
		if expected == 0 || expected > 60000 {
			valid = false
		}
		got, ok := quoteHeadBudget(headers)
		if ok != valid || (ok && got != time.Duration(expected)*time.Millisecond) {
			t.Fatalf("raw=%q got=%v,%v want=%v,%v", raw, got, ok, expected, valid)
		}
	}
	headers := http.Header{}
	headers.Add("x-xone-head-budget-ms", "250")
	headers.Add("x-xone-head-budget-ms", "250")
	if _, ok := quoteHeadBudget(headers); ok {
		t.Fatal("accepted repeated budget")
	}
}

func mustParseUint(value string) uint64 {
	var parsed uint64
	for i := 0; i < len(value); i++ {
		parsed = parsed*10 + uint64(value[i]-'0')
	}
	return parsed
}
