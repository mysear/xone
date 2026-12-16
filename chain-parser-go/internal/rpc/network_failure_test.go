package rpc

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"strings"
	"syscall"
	"testing"
	"testing/iotest"
	"time"
)

type failureTransport func(*http.Request) (*http.Response, error)

func (f failureTransport) RoundTrip(r *http.Request) (*http.Response, error) { return f(r) }

func TestNetworkFailureDetails(t *testing.T) {
	for _, tc := range []struct {
		cause error
		want  string
	}{
		{syscall.ECONNREFUSED, "connection_refused"},
		{syscall.ECONNRESET, "connection_reset"},
		{syscall.EPIPE, "broken_pipe"},
		{syscall.EADDRNOTAVAIL, "address_unavailable"},
		{syscall.EADDRINUSE, "address_in_use"},
		{syscall.EMFILE, "file_descriptor_limit"},
		{syscall.ENFILE, "file_descriptor_limit"},
		{syscall.ENETUNREACH, "network_unreachable"},
		{syscall.EHOSTUNREACH, "network_unreachable"},
		{io.EOF, "eof"},
		{io.ErrUnexpectedEOF, "truncated"},
		{&net.DNSError{Name: "private", Err: "private"}, "dns"},
		{syscall.ETIMEDOUT, "timeout"},
		{errors.New("private connection refused"), "other"},
	} {
		cause := &url.Error{URL: "https://private", Err: &net.OpError{Op: "dial", Net: "tcp", Err: tc.cause}}
		err := newNetworkFailure("request", cause)
		phase, reason, ok := NetworkFailureDetails(fmt.Errorf("wrapped: %w", err))
		if !ok || phase != "request" || reason != tc.want || strings.Contains(fmt.Sprintf("%#v", err), "private") || errors.Is(err, tc.cause) {
			t.Errorf("%v: got %s/%s, want request/%s", tc.cause, phase, reason, tc.want)
		}
	}
	for _, err := range []error{nil, context.DeadlineExceeded, errors.New("RPC_NETWORK")} {
		if phase, reason, ok := NetworkFailureDetails(err); ok || phase != "" || reason != "" {
			t.Fatalf("invented details for %v", err)
		}
	}
}

func TestNetworkFailureThroughRetryAndRecorder(t *testing.T) {
	client := New([]string{"https://example.invalid/private?token=private"}, time.Second, 4096)
	if err := client.SetPolicy(Policy{MaxAttempts: 2}); err != nil {
		t.Fatal(err)
	}
	var recorded []TransportFailure
	client.SetTransportFailureRecorder(func(_ context.Context, _, _ string, _ json.RawMessage, failure TransportFailure) error {
		recorded = append(recorded, failure)
		return nil
	})
	calls := 0
	client.HTTP.Transport = failureTransport(func(*http.Request) (*http.Response, error) {
		calls++
		if calls == 1 {
			return nil, &net.OpError{Op: "dial", Net: "tcp", Err: syscall.ECONNREFUSED}
		}
		return &http.Response{StatusCode: 200, Body: io.NopCloser(iotest.ErrReader(io.ErrUnexpectedEOF))}, nil
	})
	ctx := WithTransportFailureScope(context.Background(), context.Background())
	var out string
	err := client.Call(ctx, "eth_getCode", nil, &out)
	phase, reason, ok := NetworkFailureDetails(err)
	if !ok || phase != "body" || reason != "truncated" || Classify(err) != Transient || err.Error() != "RPC_NETWORK" {
		t.Fatal(err, phase, reason)
	}
	if calls != 2 || len(recorded) != 2 || recorded[0] != (TransportFailure{Phase: "request", Reason: "network"}) ||
		recorded[1] != (TransportFailure{Phase: "body", Reason: "network"}) {
		t.Fatal(calls, recorded)
	}
}

func TestProviderGateIsLocalAndAllowsFailover(t *testing.T) {
	ctx := WithTransportFailureScope(context.Background(), context.Background())
	for _, backup := range []bool{false, true} {
		urls := []string{"https://example.invalid/private"}
		if backup {
			urls = append(urls, "https://backup.invalid")
		}
		client := New(urls, time.Second, 4096)
		client.SetTransportFailureRecorder(func(_ context.Context, _, _ string, _ json.RawMessage, failure TransportFailure) error {
			t.Errorf("local gate recorded as transport failure: %v", failure)
			return nil
		})
		client.HTTP.Transport = failureTransport(func(req *http.Request) (*http.Response, error) {
			if req.URL.Host == "example.invalid" {
				return nil, fmt.Errorf("private: %w", ErrProviderGate)
			}
			return &http.Response{StatusCode: 200, Body: io.NopCloser(strings.NewReader(`{"jsonrpc":"2.0","id":1,"result":"0x01"}`))}, nil
		})
		var out string
		id, err := client.CallWithProvider(ctx, "eth_getCode", nil, &out)
		if backup {
			if err != nil || out != "0x01" || id != endpointID(urls[1]) {
				t.Fatal(err, out, id)
			}
			continue
		}
		var wrapped *url.Error
		if _, _, ok := NetworkFailureDetails(err); ok || !errors.Is(err, ErrProviderGate) || errors.As(err, &wrapped) ||
			err.Error() != "PROVIDER_CAPABILITY_NOT_READY" || Classify(err) != Transient {
			t.Fatal(err)
		}
	}
}
