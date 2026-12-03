package service

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/rpc"
)

func TestNormalRPCResponseIsArchivedBeforeDecodeFailureAndSurvivesReopen(t *testing.T) {
	directory := t.TempDir()
	limits := ingest.ArchiveLimits{MaxBytes: 100000, MaxRecords: 20, MaxRecordBytes: 10000}
	archive, e := ingest.OpenArchive(directory, limits)
	if e != nil {
		t.Fatal(e)
	}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/limited" {
			w.WriteHeader(http.StatusTooManyRequests)
		}
		w.Write([]byte(`not-json`))
	}))
	defer server.Close()
	client := rpc.New([]string{server.URL}, time.Second, 4096)
	tracker := newRawRecorder("evm:31337", archive)
	client.SetHTTPRecorder(tracker.captureHTTP)
	var value string
	if e = client.Call(context.Background(), "eth_chainId", []any{}, &value); e == nil {
		t.Fatal("invalid JSON accepted")
	}
	ref, ok := tracker.last()
	if !ok {
		t.Fatal("raw missing")
	}
	raw, e := archive.Read(ref)
	if e != nil {
		t.Fatal(e)
	}
	var observed struct {
		Response   []byte `json:"response"`
		HTTPStatus int    `json:"http_status"`
	}
	if json.Unmarshal(raw, &observed) != nil || string(observed.Response) != "not-json" || observed.HTTPStatus != 0 {
		t.Fatal("response not retained", string(raw))
	}
	if e = tracker.quarantine("RPC_INVALID_ENVELOPE", "chain"); e != nil {
		t.Fatal(e)
	}
	limited := rpc.New([]string{server.URL + "/limited"}, time.Second, 4096)
	limited.SetHTTPRecorder(tracker.captureHTTP)
	if e = limited.Call(context.Background(), "eth_chainId", []any{}, &value); rpc.Classify(e) != rpc.RateLimited {
		t.Fatalf("expected upstream rate limit, got %v", e)
	}
	limitedRef, ok := tracker.last()
	if !ok || limitedRef.ID == ref.ID {
		t.Fatal("raw rate limit observation missing")
	}
	raw, e = archive.Read(limitedRef)
	if e != nil || json.Unmarshal(raw, &observed) != nil || string(observed.Response) != "not-json" || observed.HTTPStatus != http.StatusTooManyRequests {
		t.Fatalf("upstream status or body missing: %v %s", e, raw)
	}
	archive.Close()
	archive, e = ingest.OpenArchive(directory, limits)
	if e != nil {
		t.Fatal(e)
	}
	defer archive.Close()
	letters, e := archive.DeadLetters()
	if e != nil || len(letters) != 1 {
		t.Fatal("DLQ not durable", e, len(letters))
	}
}

func TestTransportFailureHasItsOwnRawEvidenceKind(t *testing.T) {
	archive, err := ingest.OpenArchive(t.TempDir(), ingest.ArchiveLimits{MaxBytes: 100000, MaxRecords: 20, MaxRecordBytes: 10000})
	if err != nil {
		t.Fatal(err)
	}
	defer archive.Close()
	tracker := newRawRecorder("evm:1", archive)
	params := json.RawMessage(`["0x0000000000000000000000000000000000000001",[],{"blockHash":"0x0000000000000000000000000000000000000000000000000000000000000001","requireCanonical":true}]`)
	if err := tracker.captureTransportFailure(context.Background(), "rpc-test", "eth_getProof", params,
		rpc.TransportFailure{Phase: "request", Reason: "timeout"}); err != nil {
		t.Fatal(err)
	}
	ref, ok := tracker.last()
	if !ok {
		t.Fatal("missing transport observation")
	}
	raw, err := archive.Read(ref)
	if err != nil {
		t.Fatal(err)
	}
	var row map[string]json.RawMessage
	if err := json.Unmarshal(raw, &row); err != nil {
		t.Fatal(err)
	}
	if len(row) != 4 || string(row["source_kind"]) != `"raw-json-rpc-transport-failure"` ||
		string(row["method"]) != `"eth_getProof"` || string(row["params"]) != string(params) ||
		string(row["transport_failure"]) != `{"phase":"request","reason":"timeout"}` {
		t.Fatalf("unexpected archived transport observation: %s", raw)
	}
}
