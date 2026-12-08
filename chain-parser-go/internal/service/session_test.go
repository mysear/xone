package service

import (
	"context"
	"errors"
	"testing"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/control"
	"xone/chain-parser-go/internal/domain"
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

type baselineAuthority struct {
	writerAuthority
	allocations int
}

func (a *baselineAuthority) AllocateBaseline(_ context.Context, lease control.Lease, _ domain.SnapshotRef) (control.Lease, error) {
	a.allocations++
	return lease, nil
}

func TestFinalizedBaselineRespectsCommittedWriterFloor(t *testing.T) {
	chain := config.Chain{Key: "evm:31337", Owner: "chain-parser-go", Assignment: 1, Confirmation: "finalized"}
	store, err := reducer.Open(t.TempDir(), chain.Owner, chain.Assignment, 8)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	committed := domain.BlockRef{ChainKey: chain.Key, Number: 102, Hash: "committed"}
	older, conflicting, newer := committed, committed, committed
	older.Number, older.Hash = 100, "old"
	conflicting.Hash = "alternate"
	newer.Number, newer.Hash = 103, "new"
	for _, tc := range []struct {
		name string
		ref  domain.BlockRef
		fork bool
		want string
	}{
		{name: "behind", ref: older, want: "FINALIZED_BASELINE_BEHIND"},
		{name: "behind after revocation", ref: older, fork: true, want: "FINALIZED_BASELINE_BEHIND"},
		{name: "conflicting identity", ref: conflicting, want: "FINALIZED_BASELINE_CONFLICT"},
		{name: "same anchor", ref: committed},
		{name: "confirmed replacement", ref: conflicting, fork: true},
		{name: "new anchor", ref: newer},
	} {
		t.Run(tc.name, func(t *testing.T) {
			authority := &baselineAuthority{}
			writer := writerSession{
				pg: authority, cfg: &config.Snapshot{}, chain: chain, store: store,
				floor: domain.SnapshotRef{Block: committed, JournalSeq: 8},
			}
			snapshot := domain.Snapshot{Reference: domain.SnapshotRef{Block: tc.ref}}
			err := writer.baseline(context.Background(), &snapshot, tc.fork)
			if tc.want != "" {
				if err == nil || err.Error() != tc.want || authority.allocations != 0 {
					t.Fatalf("want %s before allocating a baseline, got err=%v allocations=%d", tc.want, err, authority.allocations)
				}
				return
			}
			if err != nil || authority.allocations != 1 {
				t.Fatalf("baseline should be allocated once, got err=%v allocations=%d", err, authority.allocations)
			}
		})
	}
}
