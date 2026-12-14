package rpc

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"slices"
	"sync"
	"testing"
	"time"
)

func TestBaselineReadLocalPreferenceAndMixedFallback(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var req struct{ Method string }
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			t.Error(err)
			return
		}
		if r.URL.Path == "/b" {
			switch req.Method {
			case "missing":
				fmt.Fprint(w, `{"jsonrpc":"2.0","id":1,"error":{"code":-32601}}`)
				return
			case "invalid":
				fmt.Fprint(w, `{"jsonrpc":"2.0","id":1,"error":{"code":-32602}}`)
				return
			case "down":
				w.WriteHeader(http.StatusBadGateway)
				return
			}
		}
		fmt.Fprintf(w, `{"jsonrpc":"2.0","id":1,"result":%q}`, r.URL.Path)
	}))
	defer server.Close()
	a, b := server.URL+"/a", server.URL+"/b"
	client := New([]string{a, b}, 5*time.Second, 1024)
	call := func(ctx context.Context, c *Client, method, want string) {
		t.Helper()
		var got string
		if err := c.Call(ctx, method, []any{}, &got); err != nil || got != want {
			t.Fatalf("%s: got %q, err %v, want %q", method, got, err, want)
		}
	}
	for _, method := range []string{"missing", "invalid", "down"} {
		ctx, read := TrackBaselineRead(t.Context(), endpointID(b))
		call(ctx, client.CopyWithHTTP(client.HTTP), "eth_call", "/b")
		call(ctx, client.ProofProvider(a)[0], "proof", "/a")
		_, peers := client.ProviderClients()
		call(ctx, peers[0], "witness", "/a")
		call(t.Context(), client, "other", "/a")
		if id, mixed := read.Result(); id != endpointID(b) || mixed || read.Failed(id) {
			t.Fatalf("proof or untracked call changed primary: %s %v", id, mixed)
		}
		call(ctx, client, method, "/a")
		if id, mixed := read.Result(); !mixed || id != "" || !read.Failed(endpointID(b)) {
			t.Fatalf("mixed fallback attributed to %q", id)
		}
	}
	if !slices.Equal(client.URLs, []string{a, b}) {
		t.Fatal("shared ordering changed")
	}
	ctx, read := TrackBaselineRead(t.Context(), endpointID(b))
	call(ctx, client, "down", "/a")
	if id, mixed := read.Result(); mixed || id != endpointID(a) || !read.Failed(endpointID(b)) {
		t.Fatal("failed attempt counted as a successful primary read")
	}
	client.quarantined[b] = true
	ctx, read = TrackBaselineRead(t.Context(), endpointID(b))
	call(ctx, client, "ok", "/a")
	if id, mixed := read.Result(); mixed || id != endpointID(a) || read.Failed(endpointID(b)) {
		t.Fatal("preference bypassed quarantine")
	}
	delete(client.quarantined, b)
	client.SetRecorder(func(context.Context, string, string, json.RawMessage, []byte) error {
		return errors.New("write failed")
	})
	ctx, read = TrackBaselineRead(t.Context(), endpointID(b))
	var out string
	if err := client.Call(ctx, "ok", []any{}, &out); !errors.Is(err, ErrRecordingFailed) {
		t.Fatalf("recording failure lost: %v", err)
	}
	if id, mixed := read.Result(); id != "" || mixed || read.Failed(endpointID(b)) {
		t.Fatal("recording error attributed to a provider")
	}
}

type baselineDeadlineTransport struct{}

func (baselineDeadlineTransport) RoundTrip(*http.Request) (*http.Response, error) {
	return nil, context.DeadlineExceeded
}

func TestBaselineReadDeadlineChargesPreferredSource(t *testing.T) {
	client := New([]string{"http://a.invalid", "http://b.invalid"}, time.Second, 1024)
	client.HTTP.Transport = baselineDeadlineTransport{}
	preferred := endpointID(client.URLs[1])
	ctx, read := TrackBaselineRead(t.Context(), preferred)
	var out string
	if err := client.Call(ctx, "read", []any{}, &out); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("deadline lost: %v", err)
	}
	if id, mixed := read.Result(); id != "" || mixed || !read.Failed(preferred) {
		t.Fatal("deadline not attributed to preferred source")
	}
}

func TestBaselineReadConcurrentResults(t *testing.T) {
	_, read := TrackBaselineRead(t.Context(), "a")
	var wg sync.WaitGroup
	for _, id := range []string{"a", "b", "a", "b"} {
		wg.Go(func() {
			read.observe(id, true, time.Now())
			read.observe(id, false, time.Time{})
			read.Result()
			read.Failed(id)
		})
	}
	wg.Wait()
	if id, mixed := read.Result(); id != "" || !mixed || !read.Failed("a") || read.Failed("b") {
		t.Fatal("concurrent mixed reads lost")
	}
}

func TestBaselineReadPromotedBudget(t *testing.T) {
	for _, tc := range []struct {
		cost, reserve int
		onlyHealthy   bool
		want          int
	}{
		{0, 0, false, 1000},
		{0, 0, true, 2000},
		{2100, 0, true, 2000},
		{1300, 0, false, 1560},
		{1900, 0, false, 1950},
		{0, 1300, false, 440},
		{2100, 0, false, 1800},
	} {
		_, read := TrackBudgetedBaselineRead(t.Context(), "preferred", time.Duration(tc.cost)*time.Millisecond, time.Duration(tc.reserve)*time.Millisecond, tc.onlyHealthy)
		if got := read.share(2*time.Second, time.Second); got != time.Duration(tc.want)*time.Millisecond {
			t.Fatalf("%+v: got %s", tc, got)
		}
	}
}
