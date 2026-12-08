package service

import (
	"context"
	"crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"sync"

	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/rpc"
)

type rawRecorder struct {
	chain       string
	archive     *ingest.Archive
	mu          sync.Mutex
	recent      *ingest.RawRef
	boot        string
	sequence    uint64
	maintenance *RawMaintenance
}

type rawRPCResponse struct {
	Kind       string          `json:"source_kind"`
	Method     string          `json:"method"`
	Params     json.RawMessage `json:"params"`
	Response   []byte          `json:"response"`
	HTTPStatus int             `json:"http_status,omitempty"`
}

func newRawRecorder(chain string, archive *ingest.Archive) *rawRecorder {
	var token [16]byte
	if _, err := rand.Read(token[:]); err != nil {
		panic(err)
	}
	return &rawRecorder{chain: chain, archive: archive, boot: hex.EncodeToString(token[:])}
}
func (r *rawRecorder) capture(ctx context.Context, provider, method string, params json.RawMessage, response []byte) error {
	return r.captureHTTP(ctx, provider, method, params, response, http.StatusOK)
}

func (r *rawRecorder) captureHTTP(ctx context.Context, provider, method string, params json.RawMessage, response []byte, status int) error {
	if e := ctx.Err(); e != nil {
		return e
	}
	if status == http.StatusOK {
		status = 0 // The original successful observation format implies HTTP 200.
	}
	observation := rawRPCResponse{"raw-json-rpc-response", method, params, response, status}
	data, e := json.Marshal(observation)
	if e != nil {
		return errors.New("SOURCE_ARCHIVE_ENCODING")
	}
	var bodyKey nativeBodyObservationKey
	if group, _ := ctx.Value(rawCaptureKey{}).(*rawCapture); group != nil && group.tracksNativeBody() {
		if tag, body := observation.nativeBodyResult(); body != nil {
			bodyKey = nativeBodyObservationKey{provider: provider, number: tag, digest: rawDigest(body)}
		}
	}
	return r.captureObservation(ctx, provider, data, bodyKey)
}

func (r *rawRecorder) captureTransportFailure(ctx context.Context, provider, method string, params json.RawMessage, failure rpc.TransportFailure) error {
	data, err := json.Marshal(struct {
		Kind    string               `json:"source_kind"`
		Method  string               `json:"method"`
		Params  json.RawMessage      `json:"params"`
		Failure rpc.TransportFailure `json:"transport_failure"`
	}{"raw-json-rpc-transport-failure", method, params, failure})
	if err != nil {
		return errors.New("SOURCE_ARCHIVE_ENCODING")
	}
	return r.captureObservation(ctx, provider, data, nativeBodyObservationKey{})
}

func (r *rawRecorder) captureObservation(ctx context.Context, provider string, data []byte, bodyKey nativeBodyObservationKey) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	hash := sha256.Sum256(data)
	group, _ := ctx.Value(rawCaptureKey{}).(*rawCapture)
	r.mu.Lock()
	maintenance := r.maintenance
	r.sequence++
	sequence := r.sequence
	r.mu.Unlock()
	if group == nil && maintenance != nil {
		return errors.New("RAW_CAPTURE_RESPONSIBILITY_REQUIRED")
	}
	owner := ingest.Owner{Chain: r.chain, ProviderID: provider, Height: 0, Hash: hex.EncodeToString(hash[:])}
	var (
		ref ingest.RawRef
		e   error
	)
	if group == nil {
		// Legacy raw evidence has no maintenance consumer: preserve Put semantics.
		ref, e = r.archive.Put(owner, data)
	} else {
		group.mu.Lock()
		defer group.mu.Unlock()
		if group.Chain != r.chain || group.Sealed || len(group.Pins) >= group.Max {
			return errors.New("RAW_CAPTURE_CLOSED_OR_BUDGET")
		}
		pin := fmt.Sprintf("http-%s-%s-%d", r.boot, group.ID, sequence)
		// Each acquisition gets its own owner alongside the exact content digest.
		// Repeated outcomes remain capturable after an earlier acquisition is GC'd.
		owner.Hash = rawDigest([]byte(owner.Hash + "/" + group.ID + "/" + fmt.Sprint(sequence)))
		if maintenance != nil {
			ref, e = maintenance.putEvidencePinned(ctx, r.chain, owner, data, pin)
		} else {
			ref, e = r.archive.PutPinned(owner, data, pin)
		}
		if e == nil {
			group.Pins = append(group.Pins, RawPin{Raw: ref, Reference: pin})
			if bodyKey.digest != "" {
				if group.NativeBodyResponses == nil {
					group.NativeBodyResponses = make(map[nativeBodyObservationKey]ingest.RawRef)
				}
				group.NativeBodyResponses[bodyKey] = ref
			}
		}
	}
	if e != nil {
		return e
	}
	r.mu.Lock()
	r.recent = &ref
	r.mu.Unlock()
	return nil
}
func (r *rawRecorder) last() (ingest.RawRef, bool) {
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.recent == nil {
		return ingest.RawRef{}, false
	}
	return *r.recent, true
}
func (r *rawRecorder) quarantine(code, scope string) error {
	ref, ok := r.last()
	if !ok {
		return nil
	}
	return r.archive.Quarantine(ingest.DeadLetter{Raw: ref, Stage: "source-collection", Code: code, Scope: scope, Message: "Last retained RPC observation for failed scope collection"})
}
