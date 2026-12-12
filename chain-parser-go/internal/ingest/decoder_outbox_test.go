package ingest

import (
	"context"
	"encoding/json"
	"errors"
	"strings"
	"testing"
)

func TestDecoderFailuresRetryWithStableKeyAndDurableAck(t *testing.T) {
	a, d, spec := repairFixture(t)
	ctx := context.Background()
	path, limits := a.Directory(), a.Limits()
	reopen := func() {
		a.Close()
		var err error
		a, err = OpenArchive(path, limits)
		if err != nil {
			t.Fatal(err)
		}
	}
	defer func() { a.Close() }()
	attempts := 0
	lost := errors.New("ack lost")
	publish := func(_ context.Context, key string, body []byte) error {
		attempts++
		var event DecoderFailure
		if err := json.Unmarshal(body, &event); err != nil {
			t.Fatal(err)
		}
		if key != d.Raw.Owner.Chain+"/"+spec.IncidentID || event.EventID != spec.IncidentID ||
			event.RawObject != d.Raw.ID+".raw" || event.ArchiveObject != d.Raw.ID+"-"+d.Raw.Digest+".blob" ||
			event.Code != d.Code || strings.Contains(string(body), d.Message) || strings.Contains(string(body), d.Raw.Owner.ProviderID) {
			t.Fatalf("unexpected failure metadata %s %s", key, body)
		}
		if ok, err := a.IsQuarantined(d.Raw); err != nil || !ok {
			t.Fatal(ok, err)
		}
		if attempts == 1 {
			return lost
		}
		return nil
	}
	if err := a.PublishDecoderFailures(ctx, publish); !errors.Is(err, lost) {
		t.Fatal(err)
	}
	reopen()
	if err := a.PublishDecoderFailures(ctx, publish); err != nil {
		t.Fatal(err)
	}
	reopen()
	if err := a.PublishDecoderFailures(ctx, publish); err != nil || attempts != 2 {
		t.Fatal(err, attempts)
	}
	if ok, err := a.IsQuarantined(d.Raw); err != nil || !ok {
		t.Fatal(ok, err)
	}
}

func TestDecoderFailuresBoundedAndCanceled(t *testing.T) {
	a, d, _ := repairFixture(t)
	for i := 0; i < 18; i++ {
		d.Scope = string(rune('a' + i))
		if err := a.Quarantine(d); err != nil {
			t.Fatal(err)
		}
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	calls := 0
	publish := func(context.Context, string, []byte) error { calls++; return nil }
	if err := a.PublishDecoderFailures(ctx, publish); !errors.Is(err, context.Canceled) || calls != 0 {
		t.Fatal(err, calls)
	}
	for _, want := range []int{16, 19, 19} {
		if err := a.PublishDecoderFailures(context.Background(), publish); err != nil || calls != want {
			t.Fatal(err, calls)
		}
	}
}
