package rpc

import (
	"errors"
	"io"
	"net"
	"syscall"
)

// ErrProviderGate signals that the local capability filter declined to send a request.
var ErrProviderGate = errors.New("PROVIDER_CAPABILITY_NOT_READY")

// Never retain the original error. It can contain a URL, query credentials,
// endpoint address or response content, even below a sanitized HTTP error.
type networkFailure struct {
	phase  string
	reason string
}

func (*networkFailure) Error() string { return "RPC_NETWORK" }

// NetworkFailureDetails returns fixed diagnostic labels from an RPC_NETWORK
// failure, including when wrapped by a provider or identity check.
func NetworkFailureDetails(err error) (phase, reason string, ok bool) {
	var failure *networkFailure
	if !errors.As(err, &failure) {
		return "", "", false
	}
	return failure.phase, failure.reason, true
}

func newNetworkFailure(phase string, cause error) error {
	var dns *net.DNSError
	var network net.Error
	reason := "other"
	switch {
	case errors.Is(cause, syscall.ECONNREFUSED):
		reason = "connection_refused"
	case errors.Is(cause, syscall.ECONNRESET):
		reason = "connection_reset"
	case errors.Is(cause, syscall.EPIPE):
		reason = "broken_pipe"
	case errors.Is(cause, syscall.EADDRNOTAVAIL):
		reason = "address_unavailable"
	case errors.Is(cause, syscall.EADDRINUSE):
		reason = "address_in_use"
	case errors.Is(cause, syscall.EMFILE), errors.Is(cause, syscall.ENFILE):
		reason = "file_descriptor_limit"
	case errors.Is(cause, syscall.ENETUNREACH), errors.Is(cause, syscall.EHOSTUNREACH):
		reason = "network_unreachable"
	case errors.Is(cause, io.ErrUnexpectedEOF):
		reason = "truncated"
	case errors.Is(cause, io.EOF):
		reason = "eof"
	case errors.As(cause, &dns):
		reason = "dns"
	case errors.As(cause, &network) && network.Timeout():
		reason = "timeout"
	}
	return &networkFailure{phase: phase, reason: reason}
}
