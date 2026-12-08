//go:build integration

package control

import (
	"context"
	"flag"
	"fmt"
	"os"
	"strings"
	"testing"
	"time"
	"xone/chain-parser-go/internal/domain"
)

var dsnFile = flag.String("control-test-dsn-file", "", "permission-restricted test DSN file")

func TestPostgresLeaseFencingAndAudit(t *testing.T) {
	if *dsnFile == "" {
		t.Fatal("dedicated integration test requires --control-test-dsn-file")
	}
	b, e := os.ReadFile(*dsnFile)
	if e != nil {
		t.Fatal("test DSN unavailable")
	}
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	p, e := Open(ctx, strings.TrimSpace(string(b)))
	if e != nil {
		t.Fatal(e)
	}
	defer p.Close()
	chain := "evm:90001"
	if e = p.Project(ctx, chain, "chain-parser-go", 1, "hash", "test"); e != nil {
		t.Fatal(e)
	}
	if e = p.Project(ctx, chain, "chain-parser-rust", 1, "hash", "test"); e == nil {
		t.Fatal("owner handoff silently accepted")
	}
	old, e := p.Acquire(ctx, chain, "chain-parser-go", 1, "old", 2000)
	if e != nil {
		t.Fatal(e)
	}
	if _, e = p.Acquire(ctx, chain, "chain-parser-go", 1, "new", 2000); e == nil {
		t.Fatal("simultaneous leader")
	}
	if e = p.Check(ctx, old, 100); e != nil {
		t.Fatal(e)
	}
	old, e = p.AllocateBaseline(ctx, old, domain.SnapshotRef{WriterEpoch: old.WriterEpoch + 100, OnlineGeneration: 50, CanonicalEpoch: 7, JournalSeq: 99})
	if e != nil || old.Generation != 51 || old.JournalSeq != 99 {
		t.Fatal(old, e)
	}
	p.Release(ctx, old)
	if _, e = p.Renew(ctx, old, 2000); e == nil {
		t.Fatal("expired lease resurrected")
	}
	next, e := p.Acquire(ctx, chain, "chain-parser-go", 1, "new", 2000)
	if e != nil || next.WriterEpoch <= old.WriterEpoch {
		t.Fatal(next, e)
	}
	if e = p.Check(ctx, old, 0); e == nil {
		t.Fatal("old holder accepted")
	}
	p.Release(ctx, next)
}

func TestOwnerAssignmentChangeFencesUnexpiredLease(t *testing.T) {
	if *dsnFile == "" {
		t.Fatal("dedicated integration test requires --control-test-dsn-file")
	}
	b, err := os.ReadFile(*dsnFile)
	if err != nil {
		t.Fatal("test DSN unavailable")
	}
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	p, err := Open(ctx, strings.TrimSpace(string(b)))
	if err != nil {
		t.Fatal(err)
	}
	defer p.Close()
	const chain = "evm:90009"
	const owner = "chain-parser-go"
	if err = p.Project(ctx, chain, owner, 1, "hash", "test"); err != nil {
		t.Fatal(err)
	}
	defer p.pool.Exec(ctx, "UPDATE xone.chain_registry SET assignment_version=1 WHERE chain_key=$1", chain)
	lease, err := p.Acquire(ctx, chain, owner, 1, "assignment-before", 120000)
	if err != nil {
		t.Fatal(err)
	}
	defer p.Release(ctx, lease)
	if err = p.Check(ctx, lease, 1000); err != nil {
		t.Fatal(err)
	}
	if _, err = p.pool.Exec(ctx, "UPDATE xone.chain_registry SET assignment_version=2 WHERE chain_key=$1", chain); err != nil {
		t.Fatal(err)
	}
	ref := domain.SnapshotRef{
		Block: domain.BlockRef{ChainKey: chain}, OwnerService: owner, OwnerAssignmentVersion: 1,
		WriterEpoch: lease.WriterEpoch, OnlineGeneration: 1, CanonicalEpoch: 1, JournalSeq: 1,
	}
	if err = p.Check(ctx, lease, 0); err == nil || err.Error() != "LEASE_EXPIRED_OR_FENCED" {
		t.Fatalf("stale assignment passed the commit fence: %v", err)
	}
	if _, err = p.Renew(ctx, lease, 120000); err == nil || err.Error() != "LEASE_NOT_OWNED" {
		t.Fatalf("stale assignment renewed its lease: %v", err)
	}
	if _, err = p.AllocateBaseline(ctx, lease, ref); err == nil || err.Error() != "LEASE_NOT_OWNED" {
		t.Fatalf("stale assignment allocated a baseline: %v", err)
	}
	if err = p.Committed(ctx, lease, ref); err == nil || err.Error() != "LEASE_EXPIRED_OR_FENCED" {
		t.Fatalf("stale assignment projected a commit: %v", err)
	}
	if err = p.Release(ctx, lease); err != nil {
		t.Fatal(err)
	}
	next, err := p.Acquire(ctx, chain, owner, 2, "assignment-after", 120000)
	if err != nil {
		t.Fatal(err)
	}
	defer p.Release(ctx, next)
	if next.Assignment != 2 || next.WriterEpoch <= lease.WriterEpoch || next.JournalSeq != lease.JournalSeq {
		t.Fatalf("unexpected takeover after reassigning the owner: %+v", next)
	}
	if current, err := p.CheckJournalAssignment(ctx, next, ref); current || err == nil || err.Error() != "JOURNAL_OWNER_MISMATCH" {
		t.Fatalf("a registry edit without migration audit admitted the old journal: %v %v", current, err)
	}
}

func TestCommittedReferenceRequiresLiveOwnerAndExactProjection(t *testing.T) {
	if *dsnFile == "" {
		t.Fatal("dedicated integration test requires --control-test-dsn-file")
	}
	b, err := os.ReadFile(*dsnFile)
	if err != nil {
		t.Fatal("test DSN unavailable")
	}
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	p, err := Open(ctx, strings.TrimSpace(string(b)))
	if err != nil {
		t.Fatal(err)
	}
	defer p.Close()

	chain := fmt.Sprintf("evm:%d", time.Now().UnixNano())
	const owner = "chain-parser-go"
	if err = p.Project(ctx, chain, owner, 1, "test-hash", "test-release"); err != nil {
		t.Fatal(err)
	}
	lease, err := p.Acquire(ctx, chain, owner, 1, "read-owner", 120000)
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = p.Release(ctx, lease) }()
	lease, err = p.AllocateBaseline(ctx, lease, domain.SnapshotRef{})
	if err != nil {
		t.Fatal(err)
	}
	ref := domain.SnapshotRef{
		Block: domain.BlockRef{ChainKey: chain}, OwnerService: owner, OwnerAssignmentVersion: lease.Assignment,
		WriterEpoch: lease.WriterEpoch, OnlineGeneration: lease.Generation, CanonicalEpoch: lease.CanonicalEpoch,
		JournalSeq: lease.JournalSeq + 1,
	}
	if err = p.CheckCommittedReference(ctx, lease, ref); err == nil || err.Error() != "LEASE_EXPIRED_OR_FENCED" {
		t.Fatalf("allocated but uncommitted reference passed: %v", err)
	}
	if err = p.Committed(ctx, lease, ref); err != nil {
		t.Fatal(err)
	}
	if err = p.CheckCommittedReference(ctx, lease, ref); err != nil {
		t.Fatalf("the current committed reference was rejected: %v", err)
	}
	for _, difference := range []struct {
		name   string
		change func(*domain.SnapshotRef)
	}{
		{"generation", func(r *domain.SnapshotRef) { r.OnlineGeneration++ }},
		{"canonical epoch", func(r *domain.SnapshotRef) { r.CanonicalEpoch++ }},
		{"journal sequence", func(r *domain.SnapshotRef) { r.JournalSeq++ }},
	} {
		t.Run(difference.name, func(t *testing.T) {
			other := ref
			difference.change(&other)
			if err := p.CheckCommittedReference(ctx, lease, other); err == nil || err.Error() != "LEASE_EXPIRED_OR_FENCED" {
				t.Fatalf("different projection passed: %v", err)
			}
		})
	}
	if _, err = p.pool.Exec(ctx, "UPDATE xone.chain_registry SET assignment_version=2 WHERE chain_key=$1", chain); err != nil {
		t.Fatal(err)
	}
	if err = p.CheckCommittedReference(ctx, lease, ref); err == nil || err.Error() != "LEASE_EXPIRED_OR_FENCED" {
		t.Fatalf("the old assignment retained current-read authority: %v", err)
	}
}

func TestAuditedOwnerMigrationKeepsOnlyPreviousJournalWatermarks(t *testing.T) {
	if *dsnFile == "" {
		t.Fatal("dedicated integration test requires --control-test-dsn-file")
	}
	b, err := os.ReadFile(*dsnFile)
	if err != nil {
		t.Fatal("test DSN unavailable")
	}
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	p, err := Open(ctx, strings.TrimSpace(string(b)))
	if err != nil {
		t.Fatal(err)
	}
	defer p.Close()
	chain := fmt.Sprintf("evm:%d", time.Now().UnixNano())
	if err = p.Project(ctx, chain, "chain-parser-go", 1, "initial", "test"); err != nil {
		t.Fatal(err)
	}
	old, err := p.Acquire(ctx, chain, "chain-parser-go", 1, "old-writer", 120000)
	if err != nil {
		t.Fatal(err)
	}
	floor := domain.SnapshotRef{
		Block: domain.BlockRef{ChainKey: chain}, OwnerService: old.Owner, OwnerAssignmentVersion: 1,
		WriterEpoch: old.WriterEpoch, CanonicalEpoch: 2, OnlineGeneration: 3, JournalSeq: 4,
	}
	var auditID int64
	if err = p.pool.QueryRow(ctx, "SELECT xone.migrate_owner_assignment($1,$2,$3,$4,$5,$6,$7)",
		chain, old.Owner, int64(1), "chain-parser-rust", int64(2), "approved", "test-2").Scan(&auditID); err != nil || auditID < 1 {
		t.Fatalf("migration did not produce an audit record: %v", err)
	}
	if err = p.Check(ctx, old, 0); err == nil || err.Error() != "LEASE_EXPIRED_OR_FENCED" {
		t.Fatalf("old assignment retained publication authority: %v", err)
	}
	next, err := p.Acquire(ctx, chain, "chain-parser-rust", 2, "new-writer", 120000)
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = p.Release(ctx, next) }()
	if current, err := p.CheckJournalAssignment(ctx, next, floor); current || err != nil {
		t.Fatalf("expected an audited predecessor, got current=%v err=%v", current, err)
	}
	allocated, err := p.AllocateBaseline(ctx, next, floor)
	if err != nil || allocated.WriterEpoch <= floor.WriterEpoch || allocated.JournalSeq != floor.JournalSeq ||
		allocated.CanonicalEpoch != floor.CanonicalEpoch || allocated.Generation <= floor.OnlineGeneration {
		t.Fatalf("the new baseline did not preserve the migration floor: %+v %v", allocated, err)
	}
	next = allocated
}
