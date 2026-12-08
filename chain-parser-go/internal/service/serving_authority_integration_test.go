//go:build integration

package service

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"strings"
	"testing"
	"time"

	"github.com/jackc/pgx/v5"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

func TestParserGETsFenceAnUnexpiredOwnerWhenPostgresAssignmentChanges(t *testing.T) {
	if *startupDSNFile == "" && *startupBroker == "" {
		t.Skip("dedicated PG/Kafka flags not configured")
	}
	if *startupDSNFile == "" || *startupBroker == "" {
		t.Fatal("both --control-test-dsn-file and --kafka-test-broker are required")
	}
	rawDSN, err := os.ReadFile(*startupDSNFile)
	if err != nil {
		t.Fatal("test DSN unavailable")
	}
	ctx, cancel := context.WithTimeout(context.Background(), 45*time.Second)
	defer cancel()
	dsn := strings.TrimSpace(string(rawDSN))
	pg, err := pgx.Connect(ctx, dsn)
	if err != nil {
		t.Fatal("isolated PG connection unavailable")
	}
	t.Cleanup(func() { _ = pg.Close(context.Background()) })

	cfg := startupIsolationConfig(t)
	cfg.Config.History.Enabled = false
	cfg.Config.Control.Backend = "postgres"
	cfg.Config.Control.DSNFile, cfg.ControlDSN = *startupDSNFile, dsn
	id := uint64(time.Now().UnixNano()%1000000000) + 10000000
	cfg.Config.Control.InstanceID = fmt.Sprintf("read-fence-%d", id)
	// Keep the first renewal outside the test deadline so the stale local
	// lease cannot be discovered by the background actor before these GETs.
	cfg.Config.Control.LeaseTTLMS, cfg.Config.Control.RenewalMS = 240000, 60000
	cfg.Config.Control.MinCommitMS = 15000
	cfg.Config.Journal.Transport = "kafka"
	cfg.Config.Journal.Kafka.Brokers = []string{*startupBroker}
	old, _, _ := actorIntegrationRPC(t, cfg.Config.Chains[0], id, nil)
	healthy, _, _ := actorIntegrationRPC(t, cfg.Config.Chains[0], id+1, nil)
	cfg.Config.Chains = []config.Chain{old, healthy}
	cfg.Config.Journal.Kafka.Topics = map[string]string{
		old.Key: startupIntegrationTopic(t, ctx), healthy.Key: startupIntegrationTopic(t, ctx),
	}
	t.Cleanup(func() {
		cleanup, finish := context.WithTimeout(context.Background(), 5*time.Second)
		defer finish()
		for _, table := range []string{"control_audit", "chain_journal_binding", "chain_lease", "chain_registry"} {
			if _, err := pg.Exec(cleanup, "DELETE FROM xone."+table+" WHERE chain_key=$1 OR chain_key=$2", old.Key, healthy.Key); err != nil {
				t.Error("isolated read-fence PG cleanup failed", err)
			}
		}
	})
	parser, err := New(cfg)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(parser.Close)
	if err := parser.Start(ctx); err != nil {
		t.Fatal(err)
	}
	actorIntegrationHeight(t, parser, old.Key, 100)
	actorIntegrationHeight(t, parser, healthy.Key, 100)
	server := httptest.NewServer(parser.Handler())
	t.Cleanup(server.Close)
	client := server.Client()
	client.Timeout = 5 * time.Second

	get := func(path string, want int, output any) {
		t.Helper()
		req, err := http.NewRequestWithContext(ctx, http.MethodGet, server.URL+path, nil)
		if err != nil {
			t.Fatal(err)
		}
		if cfg.Token != "" {
			req.Header.Set("Authorization", "Bearer "+cfg.Token)
		}
		response, err := client.Do(req)
		if err != nil {
			t.Fatalf("GET %s: %v", path, err)
		}
		defer response.Body.Close()
		if response.StatusCode != want {
			t.Fatalf("GET %s: HTTP %d, want %d", path, response.StatusCode, want)
		}
		if output != nil {
			if err := json.NewDecoder(response.Body).Decode(output); err != nil {
				t.Fatalf("GET %s returned invalid JSON: %v", path, err)
			}
		}
	}
	status := func(path string, want bool) domain.SnapshotRef {
		t.Helper()
		var result struct {
			Ready *bool              `json:"ready"`
			Ref   domain.SnapshotRef `json:"snapshot_ref"`
		}
		get(path, http.StatusOK, &result)
		if result.Ready == nil || *result.Ready != want {
			t.Fatalf("GET %s did not report ready=%t: %+v", path, want, result)
		}
		return result.Ref
	}
	oldPath, healthyPath := "/internal/chains/"+old.Key, "/internal/chains/"+healthy.Key
	oldRef := status(oldPath+"/status", true)
	healthyRef := status(healthyPath+"/status", true)
	lease := actorIntegrationLease(t, ctx, pg, old.Key)
	if oldRef.OwnerAssignmentVersion != old.Assignment || oldRef.WriterEpoch != lease.WriterEpoch ||
		lease.Holder != cfg.Config.Control.InstanceID || oldRef.JournalSeq != lease.JournalSeq {
		t.Fatalf("old owner was not serving its real committed PostgreSQL lease: ref=%+v lease=%+v", oldRef, lease)
	}
	for _, route := range []string{"/baseline", "/bootstrap", "/quote-head"} {
		get(oldPath+route, http.StatusOK, nil)
	}

	if updated, err := pg.Exec(ctx,
		"UPDATE xone.chain_registry SET assignment_version=assignment_version+1 WHERE chain_key=$1", old.Key); err != nil || updated.RowsAffected() != 1 {
		t.Fatalf("did not change exactly one owner assignment: %v", err)
	}
	after := actorIntegrationLease(t, ctx, pg, old.Key)
	local, locallyReady := parser.stores[old.Key].CurrentReference()
	if after.Holder != lease.Holder || after.WriterEpoch != lease.WriterEpoch ||
		after.ExpiresMS <= uint64(time.Now().UnixMilli()) || !locallyReady || local != oldRef {
		t.Fatalf("fixture must still have the previously ready local scope and unexpired lease: ref=%+v lease=%+v", local, after)
	}
	status(oldPath+"/status", false)
	for _, route := range []string{"/baseline", "/bootstrap", "/quote-head"} {
		get(oldPath+route, http.StatusServiceUnavailable, nil)
	}
	if current := status(healthyPath+"/status", true); current != healthyRef {
		t.Fatalf("unrelated chain changed its committed reference: before=%+v after=%+v", healthyRef, current)
	}
	status("/health/ready", true)
}
