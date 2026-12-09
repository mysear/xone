//go:build integration

package control

import (
	"context"
	"errors"
	"fmt"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"xone/chain-parser-go/internal/domain"
)

func authorityTestDSN(t *testing.T, name string) (dsn, directory string, plaintext bool) {
	t.Helper()
	path := os.Getenv(name)
	if path == "" {
		t.Skipf("isolated PostgreSQL fixture requires %s", name)
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatal("isolated PostgreSQL DSN is unavailable")
	}
	dsn = strings.TrimSpace(string(raw))
	uri, err := url.Parse(dsn)
	if err != nil {
		t.Fatal("invalid isolated PostgreSQL fixture URI")
	}
	return dsn, filepath.Dir(path), uri.Query().Get("sslmode") == "disable"
}

func TestPostgresReadOnlyOwnerConnectionIsRetired(t *testing.T) {
	dsn, directory, plaintext := authorityTestDSN(t, "XONE_AUTHORITY_TEST_DSN_FILE")
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	pg, err := OpenConfigured(ctx, dsn, directory, plaintext)
	if err != nil {
		t.Fatal(err)
	}
	defer pg.Close()
	chain := fmt.Sprintf("evm:%d", time.Now().UnixNano())
	const owner = "chain-parser-go"
	if err := pg.Project(ctx, chain, owner, 1, "read-only-handoff", "test"); err != nil {
		t.Fatal(err)
	}
	lease, err := pg.Acquire(ctx, chain, owner, 1, "current", 120000)
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = pg.Release(ctx, lease) }()
	baseline, err := pg.AllocateBaseline(ctx, lease, domain.SnapshotRef{})
	if err != nil {
		t.Fatal(err)
	}
	lease = baseline
	reference := domain.SnapshotRef{
		Block: domain.BlockRef{ChainKey: chain}, OwnerService: owner, OwnerAssignmentVersion: lease.Assignment,
		WriterEpoch: lease.WriterEpoch, OnlineGeneration: lease.Generation, CanonicalEpoch: lease.CanonicalEpoch,
		JournalSeq: lease.JournalSeq + 1,
	}
	if err := pg.Committed(ctx, lease, reference); err != nil {
		t.Fatal(err)
	}
	next := reference
	next.JournalSeq++

	for _, check := range []struct {
		name   string
		error  string
		invoke func() error
	}{
		{"lease", "CONTROL_UNAVAILABLE", func() error { return pg.Check(ctx, lease, 0) }},
		{"peer", "CONTROL_STANDBY_UNAVAILABLE", func() error { return pg.CheckStandbyAuthority(ctx, chain, owner, 1, "standby") }},
		{"projection", "CONTROL_UNAVAILABLE", func() error { return pg.CheckCommittedReference(ctx, lease, reference) }},
		{"write", "CONTROL_COMMIT_PROJECTION", func() error { return pg.Committed(ctx, lease, next) }},
		{"renew", "CONTROL_LEASE_QUERY", func() error { _, err := pg.Renew(ctx, lease, 120000); return err }},
	} {
		t.Run(check.name, func(t *testing.T) {
			if pg.pool.Stat().TotalConns() != 1 {
				t.Fatal("expected exactly one existing connection in the isolated pool")
			}
			stalePID := func() uint32 {
				stale, err := pg.pool.Acquire(ctx)
				if err != nil {
					t.Fatal(err)
				}
				defer stale.Release()
				if _, err = stale.Exec(ctx, "SET default_transaction_read_only = on"); err != nil {
					t.Fatal("unable to change the session default to read-only")
				}
				var writable bool
				if err = stale.QueryRow(ctx, "SELECT "+writableSession).Scan(&writable); err != nil || writable {
					t.Fatal("fixture did not turn the existing connection read-only")
				}
				return stale.Conn().PgConn().PID()
			}()
			if err := check.invoke(); err == nil || err.Error() != check.error {
				t.Fatalf("read-only authority result: %v, want %s", err, check.error)
			}
			if err := pg.CheckCommittedReference(ctx, lease, reference); err != nil {
				t.Fatalf("replacement connection did not see the same committed projection: %v", err)
			}
			var nextPID uint32
			if err := pg.pool.QueryRow(ctx, "SELECT pg_catalog.pg_backend_pid()").Scan(&nextPID); err != nil || nextPID == stalePID {
				t.Fatalf("the stale physical session was reused: %v", err)
			}
		})
	}
	if err := pg.Committed(ctx, lease, next); err != nil {
		t.Fatal(err)
	}
	if err := pg.CheckCommittedReference(ctx, lease, next); err != nil {
		t.Fatal(err)
	}
	if err := pg.CheckCommittedReference(ctx, lease, reference); err == nil || err.Error() != "LEASE_EXPIRED_OR_FENCED" {
		t.Fatalf("the old projection retained read authority: %v", err)
	}
}

func TestPostgresStandbyAcceptsObserverButRejectsOwnerConnection(t *testing.T) {
	dsn, directory, plaintext := authorityTestDSN(t, "XONE_AUTHORITY_TEST_STANDBY_DSN_FILE")
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	if pg, err := OpenConfigured(ctx, dsn, directory, plaintext); err == nil || err.Error() != "CONTROL_CONNECT" {
		if pg != nil {
			pg.Close()
		}
		t.Fatalf("the recovery endpoint accepted a write authority connection: %v", err)
	}
	observer, err := OpenObserverConfigured(ctx, dsn, directory, plaintext)
	if err != nil {
		t.Fatal("read-only evidence connection failed", err)
	}
	defer observer.Close()
	var inRecovery bool
	if err := observer.(*Postgres).pool.QueryRow(ctx, "SELECT pg_catalog.pg_is_in_recovery()").Scan(&inRecovery); err != nil || !inRecovery {
		t.Fatal("the isolated evidence endpoint was not a PostgreSQL recovery standby")
	}
	reference := domain.SnapshotRef{
		Block:        domain.BlockRef{ChainKey: fmt.Sprintf("evm:%d", time.Now().UnixNano())},
		OwnerService: "chain-parser-go", OwnerAssignmentVersion: 1, WriterEpoch: 1, OnlineGeneration: 1,
		CanonicalEpoch: 1, JournalSeq: 1,
	}
	if _, err := observer.ObserveCommittedHolder(ctx, reference); err == nil || err.Error() != "CONTROL_COMMITTED_CHECKPOINT_NOT_CURRENT" {
		t.Fatalf("the read-only evidence query did not preserve its semantics: %v", err)
	}
}

func TestPostgresCommittedJournalObservationRequiresPrimaryAndBinding(t *testing.T) {
	dsn, directory, plaintext := authorityTestDSN(t, "XONE_AUTHORITY_TEST_DSN_FILE")
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	pg, err := OpenConfigured(ctx, dsn, directory, plaintext)
	if err != nil {
		t.Fatal(err)
	}
	defer pg.Close()
	chain := fmt.Sprintf("evm:%d", time.Now().UnixNano())
	const owner = "chain-parser-go"
	if err := pg.Project(ctx, chain, owner, 1, "checkpoint-observation", "test"); err != nil {
		t.Fatal(err)
	}
	lease, err := pg.Acquire(ctx, chain, owner, 1, "observed-writer", 120000)
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = pg.Release(ctx, lease) }()
	lease, err = pg.AllocateBaseline(ctx, lease, domain.SnapshotRef{})
	if err != nil {
		t.Fatal(err)
	}
	ref := domain.SnapshotRef{
		Block: domain.BlockRef{ChainKey: chain}, OwnerService: owner, OwnerAssignmentVersion: lease.Assignment,
		WriterEpoch: lease.WriterEpoch, OnlineGeneration: lease.Generation, CanonicalEpoch: lease.CanonicalEpoch,
		JournalSeq: lease.JournalSeq + 1,
	}
	if err := pg.Committed(ctx, lease, ref); err != nil {
		t.Fatal(err)
	}
	observer, err := OpenObserverConfigured(ctx, dsn, directory, plaintext)
	if err != nil {
		t.Fatal(err)
	}
	defer observer.Close()
	observerDB := observer.(*Postgres)
	if _, err := observerDB.pool.Exec(ctx, "SET default_transaction_read_only=on"); err != nil {
		t.Fatal(err)
	}
	var readOnly bool
	if err := observerDB.pool.QueryRow(ctx, "SELECT pg_catalog.current_setting('transaction_read_only')::boolean").Scan(&readOnly); err != nil || !readOnly {
		t.Fatal("observer session is not read-only")
	}
	if _, err := observer.ObserveCommittedJournal(ctx, ref); !errors.Is(err, ErrCommittedCheckpointNotCurrent) {
		t.Fatalf("unbound journal qualified: %v", err)
	}
	const topic = "canonical.observed"
	const topicID = "12345678123456781234567812345678"
	if err := pg.BindJournalTopic(ctx, lease, topic, topicID, true); err != nil {
		t.Fatal(err)
	}
	projection, err := observer.ObserveCommittedJournal(ctx, ref)
	if err != nil || projection.Holder != lease.Holder || projection.Topic != topic || projection.TopicID != topicID || !projection.Matches(ref) {
		t.Fatalf("primary read-only observation did not bind the exact journal: %v", err)
	}
	stale := ref
	stale.JournalSeq++
	if _, err := observer.ObserveCommittedJournal(ctx, stale); !errors.Is(err, ErrCommittedCheckpointNotCurrent) {
		t.Fatalf("another sequence qualified against the same lease: %v", err)
	}

	t.Run("replicated row on hot standby", func(t *testing.T) {
		dsn, directory, plaintext := authorityTestDSN(t, "XONE_AUTHORITY_TEST_STANDBY_DSN_FILE")
		standby, err := OpenObserverConfigured(ctx, dsn, directory, plaintext)
		if err != nil {
			t.Fatal(err)
		}
		defer standby.Close()
		standbyDB := standby.(*Postgres)
		for {
			var inRecovery, replicated bool
			err := standbyDB.pool.QueryRow(ctx, `
				SELECT pg_catalog.pg_is_in_recovery(), EXISTS (
					SELECT 1 FROM xone.chain_lease l JOIN xone.chain_journal_binding j USING (chain_key)
					WHERE l.chain_key=$1 AND l.holder=$2 AND l.writer_epoch=$3 AND l.journal_seq=$4
					  AND l.expires_at>clock_timestamp() AND j.topic_name=$5 AND j.topic_id=$6::text::uuid
				)`, chain, lease.Holder, int64(ref.WriterEpoch), int64(ref.JournalSeq), topic, topicID).Scan(&inRecovery, &replicated)
			if err != nil || !inRecovery {
				t.Fatalf("fixture did not reach a hot standby: %v", err)
			}
			if replicated {
				break
			}
			select {
			case <-ctx.Done():
				t.Fatal("hot standby never exposed the matching live lease and binding")
			case <-time.After(25 * time.Millisecond):
			}
		}
		if _, err := standby.ObserveCommittedHolder(ctx, ref); !errors.Is(err, ErrCommittedCheckpointNotCurrent) {
			t.Fatalf("matching replicated lease qualified: %v", err)
		}
	})
}
