//go:build integration

package journal

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"flag"
	"fmt"
	"testing"
	"time"

	"github.com/twmb/franz-go/pkg/kgo"
	"github.com/twmb/franz-go/pkg/kmsg"
)

var broker = flag.String("kafka-test-broker", "", "isolated Kafka broker")
var topologyFixture = flag.Bool("kafka-kraft-topology-fixture", false, "enable the dedicated dynamic KRaft topology fixture")
var journalTransactionFixture = flag.Bool("kafka-journal-transaction-fixture", false, "enable the dedicated Kafka transaction-boundary fixture")

// EndTxn can return before the partition processes the transaction marker.
// Wait for the read_committed boundary, then exercise the actual reader once.
func waitForStableOffset(t *testing.T, ctx context.Context, k *Kafka, want int64) {
	t.Helper()
	ctx, cancel := context.WithTimeout(ctx, 5*time.Second)
	defer cancel()
	for attempt := 0; ; attempt++ {
		leader, err := k.leader(ctx)
		if err != nil {
			t.Fatal(err)
		}
		end, err := k.offset(ctx, leader, -1)
		if err != nil {
			t.Fatal(err)
		}
		if end >= want {
			return
		}
		if attempt == 0 {
			t.Logf("%s: waiting for last stable offset %d to reach %d", k.Topic, end, want)
		}
		select {
		case <-ctx.Done():
			t.Fatalf("%s: last stable offset %d did not reach %d: %v", k.Topic, end, want, ctx.Err())
		case <-time.After(10 * time.Millisecond):
		}
	}
}

func TestRealKafkaEvidenceRequiresOneTransactionPerUnit(t *testing.T) {
	if !*journalTransactionFixture {
		t.Skip("requires a disposable Kafka broker with topic creation")
	}
	if *broker == "" {
		t.Fatal("dedicated test requires --kafka-test-broker")
	}
	ctx, cancel := context.WithTimeout(context.Background(), 25*time.Second)
	defer cancel()
	topic := fmt.Sprintf("test.journal-transaction-%d", time.Now().UnixNano())
	admin, err := kgo.NewClient(kgo.SeedBrokers(*broker))
	if err != nil {
		t.Fatal(err)
	}
	defer admin.Close()
	create := kmsg.NewPtrCreateTopicsRequest()
	create.Topics = []kmsg.CreateTopicsRequestTopic{{Topic: topic, NumPartitions: 1, ReplicationFactor: 1}}
	created, err := create.RequestWith(ctx, admin)
	if err != nil || len(created.Topics) != 1 || created.Topics[0].ErrorCode != 0 {
		t.Fatalf("could not prepare disposable topic: %v", err)
	}
	producer, err := OpenKafka(ctx, []string{*broker}, topic, topic+"-writer", 1024, 8<<20, 128, 10*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	defer producer.Close()
	reader, err := OpenReadOnly(ctx, []string{*broker}, topic, 8<<20, 128)
	if err != nil {
		t.Fatal(err)
	}
	defer reader.Close()
	unit := Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: fixture(t)}
	want, err := EncodeUnit(unit)
	if err != nil {
		t.Fatal(err)
	}
	hash := sha256.Sum256(want)
	good, err := producer.Publish(ctx, unit, nil)
	if err != nil {
		t.Fatal(err)
	}
	waitForStableOffset(t, ctx, reader.k, good.Offset)
	observed, position, _, err := reader.ObserveTailPayloads(ctx, func(_ *Unit, position UnitPosition, payload []byte, hashOnKafka string) error {
		if position.BeginOffset != 0 || position.Cursor != good || !bytes.Equal(payload, want) || hashOnKafka != hex.EncodeToString(hash[:]) {
			return errors.New("Kafka evidence did not return the original payload and physical positions")
		}
		return nil
	})
	if err != nil || observed == nil || position.Cursor != good || observed.Snapshot.Reference != unit.Snapshot.Reference {
		t.Fatalf("valid transactional Unit did not qualify: %v", err)
	}
	unit.Snapshot.Reference.JournalSeq++
	unit.Snapshot.Reference.OnlineGeneration++
	frames, err := Encode(unit, 1024)
	if err != nil {
		t.Fatal(err)
	}
	produce := func(frames []Frame) (int64, int64, UnitProducer) {
		t.Helper()
		if err := producer.client.BeginTransaction(); err != nil {
			t.Fatal(err)
		}
		var records []*kgo.Record
		for _, frame := range frames {
			value, err := EncodeFrame(frame)
			if err != nil {
				t.Fatal(err)
			}
			records = append(records, &kgo.Record{Topic: topic, Partition: 0, Value: value})
		}
		if err := producer.client.ProduceSync(ctx, records...).FirstErr(); err != nil {
			t.Fatal(err)
		}
		if err := producer.client.EndTransaction(ctx, kgo.TryCommit); err != nil {
			t.Fatal(err)
		}
		identity := UnitProducer{ID: records[0].ProducerID, Epoch: records[0].ProducerEpoch}
		for _, record := range records {
			if record.ProducerID != identity.ID || record.ProducerEpoch != identity.Epoch {
				t.Fatal("fixture changed producer within one transaction")
			}
		}
		return records[0].Offset, records[len(records)-1].Offset + 1, identity
	}
	first, firstNext, firstProducer := produce(frames[:len(frames)-1])
	second, end, secondProducer := produce(frames[len(frames)-1:])
	if firstProducer != secondProducer || firstProducer.ID < 0 || firstProducer.Epoch < 0 || firstNext >= second {
		t.Fatal("fixture did not commit two separately marked transactions with the same producer tuple")
	}
	t.Logf("valid Unit %d..%d, split Unit %d..%d at %d..%d, producer %d epoch %d", 0, good.Offset, first, end, firstNext, second, firstProducer.ID, firstProducer.Epoch)
	waitForStableOffset(t, ctx, reader.k, end)
	ordinary, _, _, err := reader.ObserveTail(ctx, func(*Unit, UnitPosition) error { return nil })
	if err != nil || ordinary == nil || ordinary.Snapshot.Reference != unit.Snapshot.Reference {
		t.Fatalf("split fixture did not reach decoded journal assembly: %v", err)
	}
	const crossed = "KAFKA_JOURNAL_UNIT_CROSSES_TRANSACTION"
	if _, _, _, err := reader.ObserveTailPayloads(ctx, func(*Unit, UnitPosition, []byte, string) error { return nil }); err == nil || err.Error() != crossed {
		t.Fatalf("strict tail did not identify the transaction boundary: %v", err)
	}
	if err := reader.ObserveCommittedIntervalPayloads(ctx, Cursor{Topic: topic, Offset: first}, end,
		func(Unit, UnitPosition, UnitProducer, []byte, string) error {
			return errors.New("split Unit was emitted")
		}); err == nil || err.Error() != crossed {
		t.Fatalf("strict interval did not identify the transaction boundary: %v", err)
	}
}

func TestRealKafkaKraftTopologyObservation(t *testing.T) {
	if !*topologyFixture {
		t.Skip("requires a dedicated dynamic KRaft broker with test.topology")
	}
	if *broker == "" {
		t.Fatal("dedicated test requires --kafka-test-broker")
	}
	ctx, cancel := context.WithTimeout(context.Background(), 25*time.Second)
	defer cancel()
	const topic = "test.topology"
	writer, err := OpenKafka(ctx, []string{*broker}, topic, "test.topology-writer", 1024, 8<<20, 128, 10*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	defer writer.Close()
	snapshot := fixture(t)
	cursor, err := writer.Publish(ctx, Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: snapshot}, nil)
	if err != nil {
		t.Fatal(err)
	}
	reader, err := OpenReadOnly(ctx, []string{*broker}, topic, 8<<20, 128)
	if err != nil {
		t.Fatal(err)
	}
	defer reader.Close()
	observation, err := reader.ObserveTopology(ctx, "CONTROLLER")
	if err != nil {
		t.Fatal(err)
	}
	if observation.Partition.TopicID != reader.TopicID() || reader.TopicID() == "" ||
		len(observation.Brokers) != 1 || len(observation.Quorum.Voters) != 1 ||
		observation.Partition.LeaderID != observation.Brokers[0].ID ||
		observation.Quorum.LeaderID != observation.Quorum.Voters[0].ID ||
		observation.Quorum.Voters[0].Port == observation.Brokers[0].Port {
		t.Fatalf("native broker and controller observations did not match the dedicated fixture: %+v", observation)
	}
	waitForStableOffset(t, ctx, reader.k, cursor.Offset)
	unit, position, _, err := reader.ObserveTail(ctx, func(*Unit, UnitPosition) error { return nil })
	if err != nil || unit == nil || unit.Snapshot.Reference != snapshot.Reference || position.Cursor != cursor {
		t.Fatalf("topology did not link to the committed journal tip: unit present=%t cursor=%+v err=%v", unit != nil, position.Cursor, err)
	}
}

func TestRealKafkaTransactionsAbortAndFencing(t *testing.T) {
	if *broker == "" {
		t.Fatal("dedicated test requires --kafka-test-broker")
	}
	ctx, cancel := context.WithTimeout(context.Background(), 40*time.Second)
	defer cancel()
	open := func(topic, id string) *Kafka {
		k, e := OpenKafka(ctx, []string{*broker}, topic, id, 1024, 8<<20, 4096, 10*time.Second)
		if e != nil {
			t.Fatal(e)
		}
		t.Cleanup(k.Close)
		return k
	}
	old := open("test.fencing", "test.same-writer")
	s := fixture(t)
	cursor, e := old.Publish(ctx, Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: s}, nil)
	if e != nil {
		t.Fatal(e)
	}
	if cursor.Offset < 1 {
		t.Fatal(cursor)
	}
	next := open("test.fencing", "test.same-writer")
	s.Reference.JournalSeq++
	if _, e = old.Publish(ctx, Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: s}, nil); e == nil {
		t.Fatal("old producer was not fenced")
	}
	s.Reference.OnlineGeneration++
	s.Reference.WriterEpoch++
	if cursor, e = next.Publish(ctx, Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: s}, nil); e != nil {
		t.Fatal(e)
	}
	waitForStableOffset(t, ctx, next, cursor.Offset)
	latest, got, e := next.Tail(ctx)
	if e != nil || latest == nil || latest.Snapshot.Reference != s.Reference || got != cursor {
		t.Fatalf("takeover tail mismatch: got %+v want %+v err=%v", got, cursor, e)
	}
	stale := s
	stale.Reference.JournalSeq++
	stale.Reference.OnlineGeneration++
	stale.Reference.WriterEpoch--
	if cursor, e = next.Publish(ctx, Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: stale}, nil); e != nil {
		t.Fatal(e)
	}
	waitForStableOffset(t, ctx, next, cursor.Offset)
	if latest, _, matched, e := next.TailWithSequence(ctx, s.Reference.JournalSeq); e == nil ||
		e.Error() != "KAFKA_TAIL_FENCE_REGRESSION" || latest != nil || matched != nil {
		t.Fatal("a valid frame from an older epoch must not establish the takeover floor", e)
	}
	aborted := open("test.abort", "test.abort-writer")
	first := fixture(t)
	firstUnit := Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: first}
	rejectAfterDelivery := func() func(context.Context) error {
		calls := 0
		return func(context.Context) error {
			calls++
			if calls == 2 {
				return errors.New("LEASE_EXPIRED")
			}
			return nil
		}
	}
	if _, e = aborted.Publish(ctx, firstUnit, rejectAfterDelivery()); e == nil || e.Error() != "LEASE_EXPIRED" {
		t.Fatal("first baseline was not rejected after delivery", e)
	}
	aborted = open("test.abort", "test.abort-writer")
	waitForStableOffset(t, ctx, aborted, 1)
	latest, firstTail, matched, e := aborted.TailWithSequence(ctx, first.Reference.JournalSeq)
	if e != nil || latest != nil || matched != nil || firstTail.Offset < 1 {
		t.Fatal("aborted first write must leave an empty committed tail", latest, firstTail, matched, e)
	}
	fullTail := aborted.maxTail
	aborted.maxTail = 1
	if _, _, e = aborted.Tail(ctx); e == nil || e.Error() != "KAFKA_TAIL_BASELINE_NOT_FOUND" {
		t.Fatal("a bounded suffix must not prove an empty journal", e)
	}
	aborted.maxTail = fullTail
	if cursor, e = aborted.Publish(ctx, firstUnit, nil); e != nil {
		t.Fatal(e)
	}
	second := first
	second.Reference.JournalSeq++
	_, e = aborted.Publish(ctx, Unit{Kind: "BLOCK_COMMIT", Snapshot: second}, rejectAfterDelivery())
	if e == nil {
		t.Fatal("lease failure ignored")
	}
	replacement := open("test.abort", "test.abort-writer")
	waitForStableOffset(t, ctx, replacement, cursor.Offset+2) // Past the commit marker and into the rejected write.
	latest, got, e = replacement.Tail(ctx)
	if e != nil || latest == nil || latest.Snapshot.Reference != first.Reference || got != cursor {
		t.Fatal("aborted transaction visible", latest, e)
	}
	if k, e := OpenKafka(ctx, []string{*broker}, "test.invalid-partitions", "reject", 1024, 8<<20, 4096, 10*time.Second); e == nil {
		k.Close()
		t.Fatal("partition expansion accepted")
	}
}

// TestRealKafkaAbortsBeforeCommit verifies that post-produce failures publish
// an abort marker promptly, including when the caller has already canceled its
// context. Each case uses a fresh topic and transactional IDs so a successful
// replacement commit proves the aborted transaction did not remain open.
func TestRealKafkaAbortsBeforeCommit(t *testing.T) {
	if !*journalTransactionFixture {
		t.Skip("requires a disposable Kafka broker with topic creation")
	}
	if *broker == "" {
		t.Fatal("dedicated test requires --kafka-test-broker")
	}
	ctx, cancel := context.WithTimeout(context.Background(), 40*time.Second)
	defer cancel()

	for _, tc := range []struct {
		name string
		fail func(context.Context, context.CancelFunc, int) error
	}{
		{name: "before_commit", fail: func(_ context.Context, _ context.CancelFunc, calls int) error {
			if calls == 2 {
				return errors.New("BEFORE_COMMIT_FAILED")
			}
			return nil
		}},
		{name: "final_check", fail: func(_ context.Context, _ context.CancelFunc, _ int) error {
			return errors.New("FINAL_CHECK_FAILED")
		}},
		{name: "canceled_context", fail: func(_ context.Context, cancel context.CancelFunc, calls int) error {
			if calls == 2 {
				cancel()
				return errors.New("CALLER_CANCELED")
			}
			return nil
		}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			topic := fmt.Sprintf("test.abort-before-commit-%s-%d", tc.name, time.Now().UnixNano())
			admin, err := kgo.NewClient(kgo.SeedBrokers(*broker))
			if err != nil {
				t.Fatal(err)
			}
			defer admin.Close()
			create := kmsg.NewPtrCreateTopicsRequest()
			create.Topics = []kmsg.CreateTopicsRequestTopic{{Topic: topic, NumPartitions: 1, ReplicationFactor: 1}}
			created, err := create.RequestWith(ctx, admin)
			if err != nil || len(created.Topics) != 1 || created.Topics[0].ErrorCode != 0 {
				t.Fatalf("could not prepare disposable topic: %v", err)
			}
			writer, err := OpenKafka(ctx, []string{*broker}, topic, topic+"-failed", 1024, 8<<20, 4096, 10*time.Second)
			if err != nil {
				t.Fatal(err)
			}
			defer writer.Close()
			reader, err := OpenReadOnly(ctx, []string{*broker}, topic, 8<<20, 4096)
			if err != nil {
				t.Fatal(err)
			}
			defer reader.Close()
			unit := Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: fixture(t)}
			calls := 0
			cancelCase := func() {}
			call := func(c context.Context) error {
				calls++
				return tc.fail(c, cancelCase, calls)
			}
			if tc.name == "canceled_context" {
				caseCtx, caseCancel := context.WithCancel(ctx)
				defer caseCancel()
				cancelCase = caseCancel
				_, err = writer.Publish(caseCtx, unit, call)
			} else if tc.name == "final_check" {
				_, err = writer.PublishWithRecoveryPolicy(ctx, unit, nil, "", nil, func(c context.Context) error { return tc.fail(c, cancelCase, 1) })
			} else {
				_, err = writer.Publish(ctx, unit, call)
			}
			wantErr := tc.name
			if tc.name == "before_commit" {
				wantErr = "BEFORE_COMMIT_FAILED"
			} else if tc.name == "final_check" {
				wantErr = "FINAL_CHECK_FAILED"
			} else {
				wantErr = "CALLER_CANCELED"
			}
			if err == nil || err.Error() != wantErr {
				t.Fatalf("Publish error = %v, want %s", err, wantErr)
			}
			if !writer.sealed {
				t.Fatal("failed transaction did not seal session")
			}
			scanCtx, scanCancel := context.WithTimeout(ctx, 3*time.Second)
			abortedUnit, _, _, err := reader.ObserveTail(scanCtx, func(*Unit, UnitPosition) error { return nil })
			scanCancel()
			if err != nil {
				t.Fatalf("read_committed scan after abort failed: %v", err)
			}
			if abortedUnit != nil {
				t.Fatalf("aborted transaction produced a committed Unit: %+v", abortedUnit.Snapshot.Reference)
			}
			replacement, err := OpenKafka(ctx, []string{*broker}, topic, topic+"-replacement", 1024, 8<<20, 4096, 10*time.Second)
			if err != nil {
				t.Fatal(err)
			}
			defer replacement.Close()
			unit.Snapshot.Reference.JournalSeq++
			cursor, err := replacement.Publish(ctx, unit, nil)
			if err != nil {
				t.Fatal(err)
			}
			waitForStableOffset(t, ctx, reader.k, cursor.Offset)
			observed, _, _, err := reader.ObserveTail(ctx, func(*Unit, UnitPosition) error { return nil })
			if err != nil || observed == nil || observed.Snapshot.Reference != unit.Snapshot.Reference {
				t.Fatalf("replacement commit was not read committed: unit=%v err=%v", observed, err)
			}
		})
	}
}
