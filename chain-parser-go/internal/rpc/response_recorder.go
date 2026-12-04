package rpc

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"net"
	"net/url"
	"sync"
)

var ErrRecordingFailed = errors.New("RPC_RECORDING_FAILED")

const RecordingFailed ErrorClass = "recording_failed"

// ResponseRecorder runs synchronously before HTTP status, envelope or result
// interpretation. Only complete bodies within MaxBytes are delivered; oversized
// or interrupted reads are rejected rather than recorded as a complete response.
// Copies of params/body belong to the recorder. It must honor ctx and durably
// complete its own write before returning nil. ProviderID never contains a URL.
type ResponseRecorder func(ctx context.Context, providerID, method string, params json.RawMessage, response []byte) error
type HTTPResponseRecorder func(ctx context.Context, providerID, method string, params json.RawMessage, response []byte, status int) error

type TransportFailure struct {
	Phase         string `json:"phase"`
	Reason        string `json:"reason"`
	ResponseLimit int    `json:"response_limit,omitempty"`
}

// TransportFailureRecorder receives a failed request with no complete body.
// It uses the original read scope so an individual attempt's deadline does
// not prevent the failure from being recorded while that scope is still live.
type TransportFailureRecorder func(ctx context.Context, providerID, method string, params json.RawMessage, failure TransportFailure) error

type recorderState struct {
	mu        sync.RWMutex
	record    HTTPResponseRecorder
	transport TransportFailureRecorder
}

type transportRecordingScopeKey struct{}

// WithTransportFailureScope opts an attempt into transport observations. Both
// contexts must be part of the same read; scope retains the capture owner and
// the deadline shared by all attempts.
func WithTransportFailureScope(attempt, scope context.Context) context.Context {
	return context.WithValue(attempt, transportRecordingScopeKey{}, scope)
}

func (c *Client) recorderState() *recorderState {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.recorder == nil {
		c.recorder = &recorderState{}
	}
	return c.recorder
}

// SetRecorder shares a live recorder with both existing and later endpoint-bound
// ProviderClients. nil disables it. Callback failures are local critical errors,
// not provider failures eligible for retry, capability downgrade or failover.
func (c *Client) SetRecorder(record ResponseRecorder) {
	if record == nil {
		c.SetHTTPRecorder(nil)
		return
	}
	c.SetHTTPRecorder(func(ctx context.Context, providerID, method string, params json.RawMessage, response []byte, _ int) error {
		return record(ctx, providerID, method, params, response)
	})
}

// SetHTTPRecorder receives the upstream status along with the original body.
func (c *Client) SetHTTPRecorder(record HTTPResponseRecorder) {
	state := c.recorderState()
	state.mu.Lock()
	state.record = record
	state.mu.Unlock()
}

func (c *Client) SetTransportFailureRecorder(record TransportFailureRecorder) {
	state := c.recorderState()
	state.mu.Lock()
	state.transport = record
	state.mu.Unlock()
}

func (c *Client) recordResponse(ctx context.Context, providerID, method string, request, response []byte, status int) error {
	state := c.recorderState()
	state.mu.RLock()
	record := state.record
	state.mu.RUnlock()
	if record == nil {
		return nil
	}
	method, params, err := recordedRequest(method, request)
	if err == nil {
		err = record(ctx, providerID, method, params, append([]byte(nil), response...), status)
	}
	return responseRecordingError(ctx, providerID, err)
}

func (c *Client) recordTransportFailure(ctx context.Context, providerID, method string, request []byte, phase string, cause error) error {
	reason := transportFailureReason(cause)
	if reason == "" {
		return nil
	}
	return c.recordTransportObservation(ctx, providerID, method, request, TransportFailure{Phase: phase, Reason: reason})
}

func (c *Client) recordTransportObservation(ctx context.Context, providerID, method string, request []byte, failure TransportFailure) error {
	scope, _ := ctx.Value(transportRecordingScopeKey{}).(context.Context)
	if scope == nil || scope.Err() != nil || errors.Is(ctx.Err(), context.Canceled) {
		return nil
	}
	state := c.recorderState()
	state.mu.RLock()
	record := state.transport
	state.mu.RUnlock()
	if record == nil {
		return nil
	}
	method, params, err := recordedRequest(method, request)
	if err == nil {
		err = record(scope, providerID, method, params, failure)
	}
	return responseRecordingError(scope, providerID, err)
}

func transportFailureReason(cause error) string {
	var wrapped *url.Error
	if errors.As(cause, &wrapped) {
		// url.Error implements net.Error even for a locally rejected request.
		cause = wrapped.Err
	}
	if errors.Is(cause, context.Canceled) {
		return ""
	}
	if errors.Is(cause, context.DeadlineExceeded) {
		return "timeout"
	}
	if errors.Is(cause, io.EOF) || errors.Is(cause, io.ErrUnexpectedEOF) {
		return "network"
	}
	var network net.Error
	if errors.As(cause, &network) {
		if network.Timeout() {
			return "timeout"
		}
		return "network"
	}
	return ""
}

func recordedRequest(method string, request []byte) (string, json.RawMessage, error) {
	var envelope struct {
		Params json.RawMessage `json:"params"`
	}
	if len(request) > 0 && request[0] == '[' {
		method = batchArchiveMethod
		envelope.Params = request
	} else if err := json.Unmarshal(request, &envelope); err != nil {
		return "", nil, err
	}
	return method, append(json.RawMessage(nil), envelope.Params...), nil
}

func responseRecordingError(ctx context.Context, providerID string, err error) error {
	if err != nil {
		if contextErr := ctx.Err(); contextErr != nil && err == contextErr {
			return contextErr
		}
		return &CallError{ProviderID: providerID, Class: RecordingFailed, Code: ErrRecordingFailed.Error(), Cause: errors.Join(ErrRecordingFailed, err)}
	}
	return nil
}
