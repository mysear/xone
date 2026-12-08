//go:build integration

package control

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"os"
	"strings"
	"testing"
	"time"

	"github.com/jackc/pgx/v5/pgxpool"
	"xone/chain-parser-go/internal/domain"
)

func TestPostgresDependencyObservation(t *testing.T) {
	if *dsnFile == "" {
		t.Fatal("dedicated integration test requires --control-test-dsn-file")
	}
	contents, err := os.ReadFile(*dsnFile)
	if err != nil {
		t.Fatal("test DSN unavailable")
	}
	dsn := strings.TrimSpace(string(contents))
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	p, err := Open(ctx, dsn)
	if err != nil {
		t.Fatal(err)
	}
	defer p.Close()

	chain := fmt.Sprintf("evm:%d", time.Now().UnixNano())
	const (
		owner   = "chain-parser-go"
		holder  = "dependency-observer-fixture-holder"
		topic   = "dependency-observer-fixture-topic"
		topicID = "1234567890abcdef1234567890abcdef"
	)
	if err := p.Project(ctx, chain, owner, 7, "fixture-hash", "fixture-release"); err != nil {
		t.Fatal(err)
	}
	lease, err := p.Acquire(ctx, chain, owner, 7, holder, 120_000)
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = p.Release(ctx, lease) }()
	lease, err = p.AllocateBaseline(ctx, lease, domain.SnapshotRef{})
	if err != nil {
		t.Fatal(err)
	}
	if err := p.BindJournalTopic(ctx, lease, topic, topicID, true); err != nil {
		t.Fatal(err)
	}
	if obs, err := p.ObserveDependency(ctx, chain); obs != (PostgresDependencyObservation{}) || err == nil ||
		err.Error() != "CONTROL_DEPENDENCY_LEASE_NOT_CURRENT" {
		t.Fatalf("unpublished authority returned evidence: %+v, %v", obs, err)
	}
	ref := domain.SnapshotRef{
		Block: domain.BlockRef{ChainKey: chain}, OwnerService: owner, OwnerAssignmentVersion: lease.Assignment,
		WriterEpoch: lease.WriterEpoch, OnlineGeneration: lease.Generation, CanonicalEpoch: lease.CanonicalEpoch,
		JournalSeq: 1,
	}
	if err := p.Committed(ctx, lease, ref); err != nil {
		t.Fatal(err)
	}
	obs, err := p.ObserveDependency(ctx, chain)
	if err != nil {
		t.Fatal(err)
	}
	if obs.ChainKey != chain || obs.OwnerService != owner || obs.OwnerAssignmentVersion != ref.OwnerAssignmentVersion ||
		obs.WriterEpoch != ref.WriterEpoch || obs.OnlineGeneration != ref.OnlineGeneration ||
		obs.CanonicalEpoch != ref.CanonicalEpoch || obs.JournalSeq != ref.JournalSeq ||
		obs.LeaseRemainingMS == 0 || obs.LeaseRemainingMS > 120_000 {
		t.Fatalf("unexpected lease observation: %+v", obs)
	}
	var clusterIdentifier string
	var usable int64
	if err := p.pool.QueryRow(ctx, `SELECT system_identifier::text,
		current_setting('max_connections')::bigint-current_setting('superuser_reserved_connections')::bigint-
		coalesce(current_setting('reserved_connections', true), '0')::bigint FROM pg_catalog.pg_control_system()`).Scan(&clusterIdentifier, &usable); err != nil {
		t.Fatal("native PostgreSQL control read failed")
	}
	wantCluster, wantHolder, wantTopic := sha256.Sum256([]byte(clusterIdentifier)), sha256.Sum256([]byte(holder)), sha256.Sum256([]byte(topic))
	if obs.TopicID != topicID || obs.TopicSHA256 != hex.EncodeToString(wantTopic[:]) ||
		obs.ClusterID != hex.EncodeToString(wantCluster[:]) || obs.HolderSHA256 != hex.EncodeToString(wantHolder[:]) ||
		obs.ClientConnections < 1 || obs.UsableClientConnections != uint64(usable) {
		t.Fatalf("unexpected PostgreSQL identity or client capacity: %+v", obs)
	}
	wire, err := json.Marshal(obs)
	if err != nil || bytes.Contains(wire, []byte(holder)) || bytes.Contains(wire, []byte(topic)) || bytes.Contains(wire, []byte(clusterIdentifier)) {
		t.Fatal("observation serialized raw dependency identities")
	}

	config, err := explicitConfig(dsn, "", true)
	if err != nil {
		t.Fatal(err)
	}
	config.ConnConfig.RuntimeParams["default_transaction_read_only"] = "on"
	readOnlyPool, err := pgxpool.NewWithConfig(ctx, config)
	if err != nil {
		t.Fatal("read-only test connection unavailable")
	}
	defer readOnlyPool.Close()
	readOnly := &Postgres{pool: readOnlyPool}
	if obs, err := readOnly.ObserveDependency(ctx, chain); obs != (PostgresDependencyObservation{}) || err == nil ||
		err.Error() != "CONTROL_DEPENDENCY_PRIMARY_NOT_WRITABLE" {
		t.Fatalf("read-only default returned authority evidence: %+v, %v", obs, err)
	}
	if err := p.Release(ctx, lease); err != nil {
		t.Fatal(err)
	}
	if obs, err := p.ObserveDependency(ctx, chain); obs != (PostgresDependencyObservation{}) || err == nil ||
		err.Error() != "CONTROL_DEPENDENCY_LEASE_NOT_CURRENT" {
		t.Fatalf("expired lease returned authority evidence: %+v, %v", obs, err)
	}
}
