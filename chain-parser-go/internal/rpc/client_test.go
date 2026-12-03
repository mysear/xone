package rpc

import (
	"context"
	"fmt"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"
)

func TestWrongChainQuarantinedAndResponseBounded(t *testing.T) {
	bad := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) { fmt.Fprint(w, `{"jsonrpc":"2.0","id":1,"result":"0x1"}`) }))
	defer bad.Close()
	c := New([]string{bad.URL}, time.Second, 1024)
	if e := c.VerifyEVM(context.Background(), "evm:31337", "0x00"); e == nil {
		t.Fatal("wrong chain accepted")
	}
	huge := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		for range 2048 {
			fmt.Fprint(w, "x")
		}
	}))
	defer huge.Close()
	c = New([]string{huge.URL}, time.Second, 1024)
	var result any
	if c.Call(context.Background(), "method", []any{}, &result) == nil {
		t.Fatal("unbounded payload")
	}
}

func TestForkConfirmationRequiresDistinctAgreeingProviders(t *testing.T) {
	server := func(number, hash string) *httptest.Server {
		return httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			fmt.Fprintf(w, `{"jsonrpc":"2.0","id":1,"result":{"number":%q,"hash":%q,"parentHash":"parent"}}`, number, hash)
		}))
	}
	a, b, bad := server("0x64", "fork"), server("0x64", "fork"), server("0x64", "other")
	defer a.Close()
	defer b.Close()
	defer bad.Close()
	for _, urls := range [][]string{{a.URL}, {a.URL, a.URL}, {a.URL, bad.URL}} {
		c := New(urls, time.Second, 1024)
		if c.ConfirmEVMBlock(context.Background(), 100, "fork", "parent") == nil {
			t.Fatal("unconfirmed fork accepted")
		}
	}
	if e := New([]string{a.URL, b.URL}, time.Second, 1024).ConfirmEVMBlock(context.Background(), 100, "fork", "parent"); e != nil {
		t.Fatal(e)
	}
	wrongHeight := server("0x65", "fork")
	defer wrongHeight.Close()
	e := New([]string{a.URL, b.URL, wrongHeight.URL}, time.Second, 1024).ConfirmEVMBlock(context.Background(), 100, "fork", "parent")
	if e == nil || e.Error() != "FORK_PROVIDER_DISAGREEMENT" {
		t.Fatalf("wrong height must report provider disagreement, got %v", e)
	}
}

func TestForkConfirmationChecksPricingTimestamp(t *testing.T) {
	server := func(timestamp string) *httptest.Server {
		endpoint := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			fmt.Fprintf(w, `{"jsonrpc":"2.0","id":1,"result":{"number":"0x64","hash":"fork","parentHash":"parent","timestamp":%q}}`, timestamp)
		}))
		t.Cleanup(endpoint.Close)
		return endpoint
	}
	first := server("0x32")
	matching := server("0x32")
	conflicting := server("0x33")
	ctx := context.Background()
	if err := New([]string{first.URL, matching.URL}, time.Second, 1024).
		ConfirmEVMBlockAtTime(ctx, 100, "fork", "parent", 50_000); err != nil {
		t.Fatal(err)
	}
	err := New([]string{first.URL, conflicting.URL}, time.Second, 1024).
		ConfirmEVMBlockAtTime(ctx, 100, "fork", "parent", 50_000)
	if err == nil || err.Error() != "FORK_PROVIDER_DISAGREEMENT" {
		t.Fatalf("wrong timestamp must report provider disagreement, got %v", err)
	}
}
