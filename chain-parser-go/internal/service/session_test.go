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

func TestCommittedRecoveryFloorRequiresMatchingWatermarks(t *testing.T) {
	var empty domain.SnapshotRef
	committed := domain.SnapshotRef{
		Block:      domain.BlockRef{ChainKey: "evm:31337", Number: 102, Hash: "committed"},
		JournalSeq: 8, WriterEpoch: 4, OnlineGeneration: 3, CanonicalEpoch: 2,
	}
	older, conflicting, advanced, epochRegression := committed, committed, committed, committed
	older.JournalSeq--
	conflicting.Block.Hash = "different"
	advanced.JournalSeq++
	advanced.Block.Number++
	advanced.Block.Hash = "advanced"
	epochRegression.JournalSeq++
	epochRegression.CanonicalEpoch--
	for _, tc := range []struct {
		name         string
		pg           uint64
		local        domain.SnapshotRef
		tail         domain.SnapshotRef
		fullyExpired bool
		hasPrepare   bool
		want         domain.SnapshotRef
		wantErr      string
	}{
		{name: "first commit"},
		{name: "first uncommitted prepare with proven full empty prefix", hasPrepare: true},
		{name: "fresh store cannot identify a fully expired journal", fullyExpired: true, wantErr: "JOURNAL_COMMITTED_FLOOR_MISSING"},
		{name: "cold owner lost journal", pg: 8, fullyExpired: true, wantErr: "JOURNAL_COMMITTED_FLOOR_MISSING"},
		{name: "stale local after full retention", pg: 8, local: older, fullyExpired: true, wantErr: "JOURNAL_COMMITTED_FLOOR_MISSING"},
		{name: "unconfirmed local ahead of postgres without tail", pg: 7, local: committed, fullyExpired: true, wantErr: "JOURNAL_COMMITTED_FLOOR_MISSING"},
		{name: "local exact floor after full retention", pg: 8, local: committed, fullyExpired: true, want: committed},
		{name: "warm owner found empty replacement journal", pg: 8, local: committed, wantErr: "JOURNAL_COMMITTED_FLOOR_MISSING"},
		{name: "local exact floor cannot prove expired prepare", pg: 8, local: committed, fullyExpired: true, hasPrepare: true, wantErr: "JOURNAL_PENDING_COMMIT_UNPROVEN"},
		{name: "short retained tail below postgres", pg: 8, tail: older, wantErr: "JOURNAL_COMMITTED_FLOOR_CONFLICT"},
		{name: "short retained tail below local", pg: 7, local: committed, tail: older, wantErr: "JOURNAL_COMMITTED_FLOOR_CONFLICT"},
		{name: "same sequence conflict", pg: 8, local: committed, tail: conflicting, wantErr: "JOURNAL_COMMITTED_FLOOR_CONFLICT"},
		{name: "retained epoch regression", pg: 8, local: committed, tail: epochRegression, wantErr: "JOURNAL_COMMITTED_FLOOR_CONFLICT"},
		{name: "exact retained floor", pg: 8, local: committed, tail: committed, want: committed},
		{name: "kafka committed before postgres", pg: 8, local: committed, tail: advanced, want: advanced},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ref, err := selectCommittedRecoveryFloor(tc.pg, tc.local, tc.tail, tc.fullyExpired, tc.hasPrepare)
			if tc.wantErr != "" {
				if err == nil || err.Error() != tc.wantErr || ref != empty {
					t.Fatalf("want %s without a usable floor, got %+v and %v", tc.wantErr, ref, err)
				}
				return
			}
			if err != nil || ref != tc.want {
				t.Fatalf("want floor %+v, got %+v and %v", tc.want, ref, err)
			}
		})
	}
}

func TestJournalBindingNeedsFirstUseOrExactRetainedCommit(t *testing.T) {
	committed := domain.SnapshotRef{JournalSeq: 8, Block: domain.BlockRef{Hash: "committed"}}
	conflicting := committed
	conflicting.Block.Hash = "other"
	for _, tc := range []struct {
		name         string
		pg           uint64
		local, tail  domain.SnapshotRef
		fullyExpired bool
		hasPrepare   bool
		allow        bool
	}{
		{name: "new journal", allow: true},
		{name: "first prepare without established identity", hasPrepare: true},
		{name: "fully expired unbound journal", fullyExpired: true},
		{name: "old local with no retained unit", pg: 8, local: committed, fullyExpired: true},
		{name: "tail alone with no durable witness", pg: 8, tail: committed},
		{name: "legacy exact retained unit", pg: 8, local: committed, tail: committed, allow: true},
		{name: "legacy conflicting retained unit", pg: 8, local: committed, tail: conflicting},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if got := canEstablishJournalBinding(tc.pg, tc.local, tc.tail, tc.fullyExpired, tc.hasPrepare); got != tc.allow {
				t.Fatalf("binding permitted: got %t, want %t", got, tc.allow)
			}
		})
	}
}
