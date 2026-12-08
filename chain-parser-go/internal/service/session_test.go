package service

import (
	"context"
	"errors"
	"testing"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/reducer"
)

func TestOpenSessionRejectsClosedStoreBeforeKafkaTLS(t *testing.T) {
	chain := config.Chain{Key: "evm:31337", Owner: "chain-parser-go", Assignment: 1}
	store, err := reducer.Open(t.TempDir(), chain.Owner, chain.Assignment, 8)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	// The unconfigured Kafka profile is a deterministic sentinel before any
	// PostgreSQL or Kafka access. This fixture needs neither service.
	svc := &Service{cfg: &config.Snapshot{}, stores: map[string]*reducer.Store{chain.Key: store}}
	if writer, err := svc.openSession(context.Background(), chain); writer != nil || err == nil || err.Error() != "KAFKA_TLS_PROFILE" {
		t.Fatalf("healthy store did not reach the Kafka profile check: writer=%v, error=%v", writer != nil, err)
	}
	if err := store.Close(); err != nil {
		t.Fatal(err)
	}
	if writer, err := svc.openSession(context.Background(), chain); writer != nil || !errors.Is(err, reducer.ErrOwnerReopenRequired) {
		t.Fatalf("closed store did not stop writer acquisition: writer=%v, error=%v", writer != nil, err)
	}
}
