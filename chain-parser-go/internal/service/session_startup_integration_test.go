//go:build integration

package service

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"os"
	"strings"
	"testing"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/twmb/franz-go/pkg/kgo"
	"github.com/twmb/franz-go/pkg/kmsg"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/control"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/journal"
)

// Reuse the existing integration suite's flag names with its isolated PG/Kafka.
var startupDSNFile = flag.String("control-test-dsn-file", "", "permission-restricted test DSN file")
var startupBroker = flag.String("kafka-test-broker", "", "isolated Kafka broker")

func startupIntegrationTopic(t *testing.T, ctx context.Context) string {
	t.Helper()
	client, err := kgo.NewClient(kgo.SeedBrokers(*startupBroker))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(client.Close)
	topic := fmt.Sprintf("test.service-startup-%d", time.Now().UnixNano())
	request := kmsg.NewPtrCreateTopicsRequest()
	request.Topics = []kmsg.CreateTopicsRequestTopic{{Topic: topic, NumPartitions: 1, ReplicationFactor: 1}}
	response, err := request.RequestWith(ctx, client)
	if err != nil || len(response.Topics) != 1 || response.Topics[0].ErrorCode != 0 {
		t.Fatalf("cannot create isolated startup topic: %v %+v", err, response)
	}
	t.Cleanup(func() {
		cleanup, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		request := kmsg.NewPtrDeleteTopicsRequest()
		request.TopicNames = []string{topic}
		request.Topics = []kmsg.DeleteTopicsRequestTopic{{Topic: &topic}}
		response, err := request.RequestWith(cleanup, client)
		if err != nil || len(response.Topics) != 1 || response.Topics[0].ErrorCode != 0 {
			t.Errorf("cannot delete isolated startup topic: %v %+v", err, response)
		}
	})
	// CreateTopics can return before the broker has installed the leader.
	ready, cancel := context.WithTimeout(ctx, 5*time.Second)
	defer cancel()
	metadata := kmsg.NewPtrMetadataRequest()
	metadata.AllowAutoTopicCreation = false
	metadata.Topics = []kmsg.MetadataRequestTopic{{Topic: &topic}}
	for {
		r, err := metadata.RequestWith(ready, client)
		if err != nil {
			t.Fatal(err)
		}
		if len(r.Topics) == 1 && r.Topics[0].ErrorCode == 0 && len(r.Topics[0].Partitions) == 1 {
			p := r.Topics[0].Partitions[0]
			if p.Partition == 0 && p.ErrorCode == 0 && p.Leader >= 0 {
				return topic
			}
		}
		select {
		case <-ready.Done():
			t.Fatalf("isolated topic %s not ready: %+v", topic, r.Topics)
		case <-time.After(25 * time.Millisecond):
		}
	}
}

func cleanupIntegrationChains(t *testing.T, pg *pgx.Conn, keys ...string) {
	t.Helper()
	t.Cleanup(func() {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		for _, table := range []string{"control_audit", "chain_journal_binding", "chain_lease", "chain_registry"} {
			if _, err := pg.Exec(ctx, "DELETE FROM xone."+table+" WHERE chain_key=ANY($1::text[])", keys); err != nil {
				t.Error("isolated chain PG cleanup failed", err)
			}
		}
	})
}

func startupIntegrationService(t *testing.T, ctx context.Context, dsn string) (*Service, config.Chain) {
	t.Helper()
	pg, err := pgx.Connect(ctx, dsn)
	if err != nil {
		t.Fatal("isolated PG connection unavailable")
	}
	t.Cleanup(func() { _ = pg.Close(context.Background()) })
	cfg := startupIsolationConfig(t)
	cfg.Config.Control.LeaseTTLMS = 120000
	cfg.Config.Journal.Kafka.Brokers = []string{*startupBroker}
	// Each fault needs its own durable PG binding, including repeated runs.
	cfg.Config.Chains[0].Key = fmt.Sprintf("evm:%d", time.Now().UnixNano())
	chain := cfg.Config.Chains[0]
	cleanupIntegrationChains(t, pg, chain.Key)
	cfg.Config.Journal.Kafka.Topics = map[string]string{chain.Key: startupIntegrationTopic(t, ctx)}
	s, err := New(cfg)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(s.Close)
	s.control, err = control.Open(ctx, dsn)
	if err != nil {
		t.Fatal(err)
	}
	return s, chain
}

func startupIntegrationSnapshot(t *testing.T, ctx context.Context, chain config.Chain) domain.Snapshot {
	t.Helper()
	snapshot, err := testSnapshotSource(t)(ctx, chain)
	if err != nil {
		t.Fatal(err)
	}
	snapshot.Reference.Block.ChainKey = chain.Key
	for i := range snapshot.Pools {
		snapshot.Pools[i].ChainKey = chain.Key
	}
	snapshot.Reference.ScopeHash, err = domain.ScopeHash(snapshot.Pools)
	if err != nil {
		t.Fatal(err)
	}
	return snapshot
}

// EndTxn may finish before the transaction marker becomes visible to read_committed.
func waitForStartupCommit(t *testing.T, ctx context.Context, k *journal.Kafka, want domain.SnapshotRef) {
	t.Helper()
	ctx, cancel := context.WithTimeout(ctx, 5*time.Second)
	defer cancel()
	for {
		tail, _, err := k.Tail(ctx)
		if err != nil {
			t.Fatal(err)
		}
		if tail != nil && tail.Snapshot.Reference.JournalSeq >= want.JournalSeq {
			if tail.Snapshot.Reference != want {
				t.Fatal("unexpected committed startup reference", tail.Snapshot.Reference)
			}
			return
		}
		select {
		case <-ctx.Done():
			t.Fatal("startup commit not visible", want.JournalSeq, ctx.Err())
		case <-time.After(25 * time.Millisecond):
		}
	}
}

// Real post-Acquire failures must release their lease even though openSession
// returns no writer for Start to close. Keep conflicting prepared evidence for
// normal reconciliation, and prevent the previously readable local baseline.
func TestStartupSessionFailureReleasesAcquiredLease(t *testing.T) {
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
	for _, fault := range []string{"owner-mismatch", "prepared-conflict"} {
		t.Run(fault, func(t *testing.T) {
			ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
			defer cancel()
			s, chain := startupIntegrationService(t, ctx, strings.TrimSpace(string(rawDSN)))
			// Establish the real binding on empty state before injecting a conflict.
			initial, err := s.openSession(ctx, chain)
			if err != nil {
				t.Fatal(err)
			}
			topic := initial.kafka.Topic
			initial.close()
			baseline := startupIntegrationSnapshot(t, ctx, chain)
			store := s.stores[chain.Key]
			if err = store.ApplyLocal(journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: baseline}); err != nil {
				t.Fatal(err)
			}
			committed := startupIntegrationSnapshot(t, ctx, chain)
			var pendingHash string
			want := "JOURNAL_OWNER_MISMATCH"
			if fault == "owner-mismatch" {
				committed.Reference.OwnerService = "chain-parser-rust"
			} else {
				pending := startupIntegrationSnapshot(t, ctx, chain)
				pending.Reference.OnlineGeneration++
				pending.Reference.WriterEpoch++
				pending.Reference.JournalSeq++
				unit := journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: pending}
				if err = store.Prepare(unit); err != nil {
					t.Fatal(err)
				}
				pendingHash, err = unit.CanonicalHash()
				if err != nil {
					t.Fatal(err)
				}
				committed.Reference = pending.Reference
				committed.Pools[0].Reserve0, err = domain.ParseAmount("1000001")
				if err != nil {
					t.Fatal(err)
				}
				want = "PREPARED_JOURNAL_CONFLICT"
			}
			seed, err := journal.OpenKafka(ctx, []string{*startupBroker}, topic, topic+"-seed", 1024, s.cfg.Config.Journal.MaxBytes, s.cfg.Config.Journal.Kafka.MaxTailRecords, 10*time.Second)
			if err != nil {
				t.Fatal(err)
			}
			defer seed.Close()
			if _, err = seed.Publish(ctx, journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: committed}, nil); err != nil {
				t.Fatal(err)
			}
			waitForStartupCommit(t, ctx, seed, committed.Reference)
			writer, err := s.openSession(ctx, chain)
			if writer != nil {
				writer.close()
				t.Fatal("conflicting startup unexpectedly returned a writer")
			}
			if err == nil || err.Error() != want {
				t.Fatal("did not reach the intended post-Acquire failure", err, want)
			}
			if _, ready := store.Current(); ready {
				t.Fatal("failed writer left old baseline readable")
			}
			peer, err := s.control.Acquire(ctx, chain.Key, chain.Owner, chain.Assignment, "startup-release-peer", s.cfg.Config.Control.LeaseTTLMS)
			if err != nil {
				t.Fatal("failed writer leaked its unexpired lease", err)
			}
			if err = s.control.Release(ctx, peer); err != nil {
				t.Fatal(err)
			}
			pending, err := store.Prepared()
			if err != nil {
				t.Fatal(err)
			}
			if pendingHash == "" {
				if pending != nil {
					t.Fatal("owner mismatch fabricated prepared evidence")
				}
			} else if pending == nil {
				t.Fatal("failed session discarded conflicting prepared evidence")
			} else if actual, err := pending.CanonicalHash(); err != nil || actual != pendingHash {
				t.Fatal("failed session modified conflicting prepared evidence", err)
			}
		})
	}
}

func TestWriterRechecksScopeBeforeKafkaCommit(t *testing.T) {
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
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	s, chain := startupIntegrationService(t, ctx, strings.TrimSpace(string(rawDSN)))
	writer, err := s.openSession(ctx, chain)
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if writer != nil {
			writer.close()
		}
	}()
	first := startupIntegrationSnapshot(t, ctx, chain)
	first.Reference.Block.TimestampMS = uint64(time.Now().Unix()) * 1000
	if err = writer.baseline(ctx, &first, false); err != nil {
		t.Fatal(err)
	}
	if err = writer.publish(ctx, journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: first}); err != nil {
		t.Fatal(err)
	}
	waitForStartupCommit(t, ctx, writer.kafka, first.Reference)
	peer, err := control.Open(ctx, strings.TrimSpace(string(rawDSN)))
	if err != nil {
		t.Fatal(err)
	}
	defer peer.Close()
	scopeChanged := errors.New("TEST_SCOPE_CHANGED")
	for _, fault := range []string{"scope-changed", "lease-released"} {
		next := first
		if err = writer.baseline(ctx, &next, false); err != nil {
			t.Fatal(err)
		}
		calls := 0
		err = writer.publishOwner(ctx, journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: next}, nil, func() error {
			calls++
			if calls < 3 {
				return nil
			}
			if fault == "scope-changed" {
				return scopeChanged
			}
			// After ProduceSync, revoke through a separate connection while
			// the scope check itself still succeeds.
			return peer.Release(ctx, writer.lease)
		})
		if calls != 3 || (fault == "scope-changed" && !errors.Is(err, scopeChanged)) ||
			(fault == "lease-released" && (err == nil || err.Error() != "LEASE_EXPIRED_OR_FENCED")) {
			t.Fatalf("%s: calls=%d error=%v", fault, calls, err)
		}
		writer.close()
		writer, err = s.openSession(ctx, chain)
		if err != nil {
			t.Fatal(err)
		}
		tail, _, err := writer.kafka.Tail(ctx)
		if err != nil || tail == nil || tail.Snapshot.Reference != first.Reference {
			t.Fatalf("%s: expected only the first committed baseline in Kafka: %v", fault, err)
		}
		if writer.floor != first.Reference || writer.store.DurableRef() != first.Reference {
			t.Fatalf("%s: rejected baseline survived transaction fencing", fault)
		}
		if pending, err := writer.store.Prepared(); err != nil || pending != nil {
			t.Fatalf("%s: uncommitted prepare survived reconciliation: %v", fault, err)
		}
	}
	recovered := first
	if err = writer.baseline(ctx, &recovered, false); err != nil {
		t.Fatal(err)
	}
	if err = writer.publish(ctx, journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: recovered}); err != nil {
		t.Fatal(err)
	}
	waitForStartupCommit(t, ctx, writer.kafka, recovered.Reference)
	if recovered.Reference.JournalSeq != first.Reference.JournalSeq+1 || writer.store.DurableRef() != recovered.Reference {
		t.Fatal("recovered writer did not commit the next baseline")
	}
}
