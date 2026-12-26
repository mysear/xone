package journal

import (
	"context"
	"crypto/tls"
	"encoding/hex"
	"encoding/json"
	"errors"
	"time"

	"github.com/twmb/franz-go/pkg/kerr"
	"github.com/twmb/franz-go/pkg/kgo"
	"github.com/twmb/franz-go/pkg/kmsg"
)

type Kafka struct {
	client         *kgo.Client
	brokers        []string
	Topic          string
	chunkBytes     int
	maxBytes       int
	maxTail        int
	topicID        [16]byte
	requireTopicID bool
	sealed         bool
}

func brokerOptions(brokers []string, transport []*tls.Config) ([]kgo.Opt, error) {
	options := []kgo.Opt{kgo.SeedBrokers(brokers...)}
	if len(transport) > 1 {
		return nil, errors.New("KAFKA_TLS_PROFILE")
	}
	if len(transport) == 1 && transport[0] != nil {
		config := transport[0]
		if config.InsecureSkipVerify || config.ServerName != "" || config.RootCAs == nil || len(config.Certificates) != 1 {
			return nil, errors.New("KAFKA_TLS_PROFILE")
		}
		// Franz-go supplies the server name from each broker address, including
		// discovered brokers reached during recovery and after leadership changes.
		options = append(options, kgo.DialTLSConfig(config))
	}
	return options, nil
}

func OpenKafka(ctx context.Context, brokers []string, topic, transactionID string, chunkBytes, maxBytes, maxTail int, timeout time.Duration, transport ...*tls.Config) (*Kafka, error) {
	opts, e := brokerOptions(brokers, transport)
	if e != nil {
		return nil, e
	}
	opts = append(opts, kgo.RequiredAcks(kgo.AllISRAcks()), kgo.RecordPartitioner(kgo.ManualPartitioner()), kgo.ProducerBatchCompression(kgo.NoCompression()), kgo.ProducerBatchMaxBytes(int32(chunkBytes*3)))
	if transactionID != "" {
		opts = append(opts, kgo.TransactionalID(transactionID), kgo.TransactionTimeout(timeout))
	}
	client, e := kgo.NewClient(opts...)
	if e != nil {
		return nil, errors.New("KAFKA_CLIENT_CONFIG")
	}
	k := &Kafka{client: client, brokers: brokers, Topic: topic, chunkBytes: chunkBytes, maxBytes: maxBytes, maxTail: maxTail}
	if _, e = k.leader(ctx); e != nil {
		client.Close()
		return nil, e
	}
	if transactionID != "" {
		initCtx, cancel := context.WithTimeout(ctx, timeout)
		defer cancel()
		for {
			_, _, e = client.ProducerID(initCtx)
			if e == nil {
				break
			}
			if !errors.Is(e, kerr.ConcurrentTransactions) && !kerr.IsRetriable(e) {
				client.Close()
				return nil, errors.New("KAFKA_INIT_TRANSACTIONS_FATAL")
			}
			timer := time.NewTimer(100 * time.Millisecond)
			select {
			case <-initCtx.Done():
				timer.Stop()
				client.Close()
				return nil, errors.New("KAFKA_INIT_TRANSACTIONS_TIMEOUT")
			case <-timer.C:
			}
		}
	}

	return k, nil
}
func (k *Kafka) Close() { k.client.Close() }
func (k *Kafka) leader(ctx context.Context) (int32, error) {
	partition, err := k.leaderPartition(ctx)
	return partition.Leader, err
}

func (k *Kafka) leaderPartition(ctx context.Context) (kmsg.MetadataResponseTopicPartition, error) {
	q := kmsg.NewPtrMetadataRequest()
	q.AllowAutoTopicCreation = false
	topic := k.Topic
	q.Topics = []kmsg.MetadataRequestTopic{{Topic: &topic}}
	raw, e := k.client.Request(ctx, q)
	if e != nil {
		return kmsg.MetadataResponseTopicPartition{}, errors.New("KAFKA_METADATA")
	}
	r, ok := raw.(*kmsg.MetadataResponse)
	if !ok || len(r.Topics) != 1 || r.Topics[0].Topic == nil || *r.Topics[0].Topic != k.Topic || r.Topics[0].ErrorCode != 0 || len(r.Topics[0].Partitions) != 1 || r.Topics[0].Partitions[0].Partition != 0 || r.Topics[0].Partitions[0].ErrorCode != 0 {
		return kmsg.MetadataResponseTopicPartition{}, errors.New("KAFKA_REQUIRES_SINGLE_PARTITION")
	}
	if k.topicID != ([16]byte{}) && k.topicID != r.Topics[0].TopicID {
		return kmsg.MetadataResponseTopicPartition{}, errors.New("KAFKA_TOPIC_ID_CHANGED")
	}
	k.topicID = r.Topics[0].TopicID
	return r.Topics[0].Partitions[0], nil
}

func (k *Kafka) TopicID() string { return hex.EncodeToString(k.topicID[:]) }

// RequireTopicID prohibits name-only reads for a bound canonical journal.
func (k *Kafka) RequireTopicID() error {
	if k.topicID == ([16]byte{}) {
		return errors.New("KAFKA_TOPIC_ID_REQUIRED")
	}
	k.requireTopicID = true
	return nil
}

func (k *Kafka) Publish(ctx context.Context, unit Unit, beforeCommit func(context.Context) error) (Cursor, error) {
	return k.PublishWithCheckpoint(ctx, unit, nil, beforeCommit)
}
func (k *Kafka) PublishWithCheckpoint(ctx context.Context, unit Unit, notice *CheckpointNotice, beforeCommit func(context.Context) error) (Cursor, error) {
	return k.PublishWithRecoveryPolicy(ctx, unit, notice, "", beforeCommit, nil)
}

// The optional policy travels with the closing frame. It cannot change the
// canonical Unit, the prepared transaction's identity or any reader offset.
// finalCheck runs after the final scope and topic checks, within the original
// transaction deadline. A failed check aborts the Kafka transaction and seals the session. The local prepare is left for reconciliation.
func (k *Kafka) PublishWithRecoveryPolicy(ctx context.Context, unit Unit, notice *CheckpointNotice, policy string, beforeCommit, finalCheck func(context.Context) error) (Cursor, error) {
	if k.sealed {
		return Cursor{}, errors.New("KAFKA_SESSION_SEALED")
	}
	if beforeCommit != nil {
		if e := beforeCommit(ctx); e != nil {
			return Cursor{}, e
		}
	}
	if _, e := k.leader(ctx); e != nil {
		return Cursor{}, e
	}
	frames, e := Encode(unit, k.chunkBytes)
	if e != nil {
		return Cursor{}, e
	}
	if frames[0].PayloadBytes > uint64(k.maxBytes) {
		return Cursor{}, errors.New("JOURNAL_UNIT_LIMIT")
	}
	records, e := prepareKafkaRecords(k.Topic, frames, unit, notice, policy)
	if e != nil {
		return Cursor{}, e
	}
	if e = k.client.BeginTransaction(); e != nil {
		return Cursor{}, errors.New("KAFKA_BEGIN_TRANSACTION")
	}
	results := k.client.ProduceSync(ctx, records...)
	if results.FirstErr() != nil {
		k.abortAndClose(ctx)
		return Cursor{}, errors.New("KAFKA_PRODUCE_FAILED")
	}
	if beforeCommit != nil {
		if e = beforeCommit(ctx); e != nil {
			k.abortAndClose(ctx)
			return Cursor{}, e
		}
	}
	if k.requireTopicID {
		if _, e = k.leader(ctx); e != nil {
			k.abortAndClose(ctx)
			return Cursor{}, e
		}
	}
	if finalCheck != nil {
		if e = finalCheck(ctx); e != nil {
			k.abortAndClose(ctx)
			return Cursor{}, e
		}
	}
	if e = k.client.EndTransaction(ctx, kgo.TryCommit); e != nil {
		k.sealed = true
		k.client.Close()
		return Cursor{}, errors.New("KAFKA_COMMIT_OUTCOME_UNKNOWN")
	}
	if k.requireTopicID {
		if _, e = k.leader(ctx); e != nil {
			k.sealed = true
			k.client.Close()
			return Cursor{}, e
		}
	}
	return Cursor{k.Topic, 0, records[len(records)-1].Offset + 1}, nil
}

// prepareKafkaRecords performs all deterministic serialization and header
// construction before a transaction is opened. This keeps local validation
// failures from leaving an open transaction on the producer.
func prepareKafkaRecords(topic string, frames []Frame, unit Unit, notice *CheckpointNotice, policy string) ([]*kgo.Record, error) {
	records := make([]*kgo.Record, 0, len(frames))
	for _, frame := range frames {
		b, e := EncodeFrame(frame)
		if e != nil {
			return nil, errors.New("KAFKA_ENCODE")
		}
		records = append(records, &kgo.Record{Topic: topic, Partition: 0, Key: []byte(frame.Reference.Block.ChainKey), Value: b})
	}
	if notice != nil && notice.eligible(unit.Snapshot.Reference) {
		value, err := json.Marshal(notice)
		if err != nil || len(value) > 4096 {
			return nil, errors.New("CHECKPOINT_DECLARATION_INVALID")
		}
		records[0].Headers = append(records[0].Headers, kgo.RecordHeader{Key: checkpointHeader, Value: value})
	}
	if policy != "" {
		records[len(records)-1].Headers = append(records[len(records)-1].Headers, kgo.RecordHeader{Key: recoveryHeader, Value: []byte(frames[0].PayloadSHA256 + policy)})
	}
	return records, nil
}

// abortAndClose seals a producer after a transaction has started. The caller's
// context may already be canceled because the lease or operation expired, so
// use a short independent deadline for the abort marker. Abort errors are
// deliberately ignored so the original operation error remains observable.
func (k *Kafka) abortAndClose(ctx context.Context) {
	k.sealed = true
	abortCtx, cancel := context.WithTimeout(context.WithoutCancel(ctx), 2*time.Second)
	defer cancel()
	_ = k.client.AbortBufferedRecords(abortCtx)
	_ = k.client.EndTransaction(abortCtx, kgo.TryAbort)
	k.client.Close()
}
func (k *Kafka) offset(ctx context.Context, leader int32, timestamp int64) (int64, error) {
	q := kmsg.NewPtrListOffsetsRequest()
	q.ReplicaID = -1
	q.IsolationLevel = 1
	p := kmsg.NewListOffsetsRequestTopicPartition()
	p.Partition = 0
	p.Timestamp = timestamp
	q.Topics = []kmsg.ListOffsetsRequestTopic{{Topic: k.Topic, Partitions: []kmsg.ListOffsetsRequestTopicPartition{p}}}
	raw, e := k.client.Broker(int(leader)).Request(ctx, q)
	if e != nil {
		return 0, errors.New("KAFKA_OFFSETS")
	}
	r, ok := raw.(*kmsg.ListOffsetsResponse)
	if !ok || len(r.Topics) != 1 || r.Topics[0].Topic != k.Topic || len(r.Topics[0].Partitions) != 1 || r.Topics[0].Partitions[0].Partition != 0 || r.Topics[0].Partitions[0].ErrorCode != 0 || r.Topics[0].Partitions[0].Offset < 0 {
		return 0, errors.New("KAFKA_OFFSETS")
	}
	return r.Topics[0].Partitions[0].Offset, nil
}

func (k *Kafka) fetchPartition(raw any, responseError string, requireTopicID bool) (*kmsg.FetchResponseTopicPartition, error) {
	r, ok := raw.(*kmsg.FetchResponse)
	if !ok || r.ErrorCode != 0 || len(r.Topics) != 1 || len(r.Topics[0].Partitions) != 1 || r.Topics[0].Partitions[0].Partition != 0 {
		return nil, errors.New(responseError)
	}
	topic := &r.Topics[0]
	if r.Version >= 13 {
		if topic.TopicID != k.topicID {
			return nil, errors.New("KAFKA_TOPIC_ID_CHANGED")
		}
	} else if requireTopicID || k.requireTopicID || topic.Topic != k.Topic {
		return nil, errors.New("KAFKA_FETCH_TOPIC_IDENTITY")
	}
	return &topic.Partitions[0], nil
}

// VerifyEmptyRetainedBoundary checks all three watermarks in one UUID-addressed
// Fetch response. The caller must already have fenced the previous writer.
func (k *Kafka) VerifyEmptyRetainedBoundary(ctx context.Context, end int64) error {
	if err := k.RequireTopicID(); err != nil {
		return err
	}
	before, err := k.leaderPartition(ctx)
	if err != nil {
		return err
	}
	if before.LeaderEpoch < 0 || before.Leader < 0 || end <= 0 {
		return errors.New("KAFKA_RECOVERY_EMPTY_BOUNDARY_UNPROVEN")
	}
	request := kmsg.NewPtrFetchRequest()
	request.ReplicaID = -1
	request.IsolationLevel = 1
	request.MaxBytes = 1
	partition := kmsg.NewFetchRequestTopicPartition()
	partition.Partition = 0
	partition.CurrentLeaderEpoch = before.LeaderEpoch
	partition.FetchOffset = end
	partition.PartitionMaxBytes = 1
	request.Topics = []kmsg.FetchRequestTopic{{Topic: k.Topic, TopicID: k.topicID, Partitions: []kmsg.FetchRequestTopicPartition{partition}}}
	response, err := k.client.Broker(int(before.Leader)).Request(ctx, request)
	if err != nil {
		return errors.New("KAFKA_RECOVERY_EMPTY_BOUNDARY_UNPROVEN")
	}
	observed, err := k.fetchPartition(response, "KAFKA_RECOVERY_EMPTY_BOUNDARY_UNPROVEN", true)
	if err != nil {
		return err
	}
	if observed.ErrorCode != 0 || observed.LogStartOffset != end || observed.LastStableOffset != end ||
		observed.HighWatermark != end || len(observed.RecordBatches) != 0 {
		return errors.New("KAFKA_RECOVERY_EMPTY_BOUNDARY_MISMATCH")
	}
	after, err := k.leaderPartition(ctx)
	if err != nil {
		return err
	}
	if before.Leader != after.Leader || before.LeaderEpoch != after.LeaderEpoch {
		return errors.New("KAFKA_RECOVERY_EMPTY_BOUNDARY_UNPROVEN")
	}
	return nil
}

// Tail scans a finite read_committed window after fencing, including aborted/control offsets.
// The exported Kafka parser returns the physical next offset even for filtered control batches.
func (k *Kafka) Tail(ctx context.Context) (*Unit, Cursor, error) {
	return k.tail(ctx, nil, nil, nil)
}

type TailAnchor struct {
	TopicID  string
	Position UnitPosition
	UnitHash string
}

// TailFromAnchor verifies the retained anchor and reads all complete units up
// to the same read_committed offset fence used by the normal full tail scan.
func (k *Kafka) TailFromAnchor(ctx context.Context, anchor TailAnchor) (*Unit, Cursor, int64, error) {
	var start int64
	latest, cursor, err := k.tail(ctx, nil, &start, &anchor)
	return latest, cursor, start, err
}

type TailMatch struct {
	Unit   Unit
	Cursor Cursor
}

// RecoveryEvidence holds the exact committed protobuf, never a re-encoding.
// Only the last complete policy-bound Unit is retained for takeover.
type RecoveryEvidence struct {
	Policy        string
	TopicID       string
	Position      UnitPosition
	Payload       []byte
	PayloadSHA256 string
}

type RecoveryTail struct {
	Evidence     RecoveryEvidence
	Latest       *Unit
	Cursor       Cursor
	Prepared     *TailMatch
	FullyExpired bool
}

// TailWithSequence finds a prepared unit's sequence inside the same bounded
// committed window used to establish the writer's latest journal floor.
func (k *Kafka) TailWithSequence(ctx context.Context, sequence uint64) (*Unit, Cursor, *TailMatch, error) {
	tail, err := k.ReadRecoveryTail(ctx, sequence)
	return tail.Latest, tail.Cursor, tail.Prepared, err
}

// ReadRecoveryTail also distinguishes verified empty prefixes from an empty
// bounded window whose prefix is no longer retained.
func (k *Kafka) ReadRecoveryTail(ctx context.Context, sequence uint64) (RecoveryTail, error) {
	return k.ReadBoundRecoveryTail(ctx, sequence, nil)
}

const recoveryHeader = "XONE_EVM_RECOVERY_V1"

func recoveryPolicy(record *kgo.Record, digest string) string {
	var policy string
	for _, header := range record.Headers {
		if header.Key != recoveryHeader {
			continue
		}
		if policy != "" || len(header.Value) != 128 || string(header.Value[:64]) != digest {
			return ""
		}
		policy = string(header.Value[64:])
	}
	return policy
}

func (k *Kafka) ReadBoundRecoveryTail(ctx context.Context, sequence uint64, anchor *TailAnchor) (RecoveryTail, error) {
	var match *TailMatch
	var start int64
	var evidence RecoveryEvidence
	latest, cursor, err := k.tailPayloads(ctx, func(unit *Unit, position UnitPosition, _ []byte, _ string) error {
		if unit.Snapshot.Reference.JournalSeq != sequence {
			return nil
		}
		match = &TailMatch{Unit: *unit, Cursor: position.Cursor}
		return nil
	}, &start, anchor, true, &evidence)
	if err != nil {
		return RecoveryTail{}, err
	}
	return RecoveryTail{Evidence: evidence, Latest: latest, Cursor: cursor, Prepared: match, FullyExpired: latest == nil && start > 0}, nil
}

func (k *Kafka) tail(ctx context.Context, observe func(*Unit, UnitPosition) error, windowStart *int64, anchor *TailAnchor) (*Unit, Cursor, error) {
	if observe == nil {
		return k.tailPayloads(ctx, nil, windowStart, anchor, false, nil)
	}
	return k.tailPayloads(ctx, func(unit *Unit, position UnitPosition, _ []byte, _ string) error {
		return observe(unit, position)
	}, windowStart, anchor, false, nil)
}

func (k *Kafka) tailPayloads(ctx context.Context, observe func(*Unit, UnitPosition, []byte, string) error, windowStart *int64, anchor *TailAnchor, transactional bool, evidence *RecoveryEvidence) (*Unit, Cursor, error) {
	leader, e := k.leader(ctx)
	if e != nil {
		return nil, Cursor{}, e
	}
	low, e := k.offset(ctx, leader, -2)
	if e != nil {
		return nil, Cursor{}, e
	}
	end, e := k.offset(ctx, leader, -1)
	if e != nil {
		return nil, Cursor{}, e
	}
	start := max(low, end-int64(k.maxTail))
	if anchor != nil {
		start, e = k.anchorScanStart(*anchor, start, end)
		if e != nil {
			return nil, Cursor{}, e
		}
	}
	if windowStart != nil {
		*windowStart = start
	}
	at := start
	var beginOffset int64
	var producer UnitProducer
	lastRecordOffset := start - 1
	assembler := NewAssembler(k.maxBytes)
	var latest *Unit
	sawCommittedRecord := false
	cursor := Cursor{Topic: k.Topic, Partition: 0, Offset: end}
	for at < end {
		q := kmsg.NewPtrFetchRequest()
		q.ReplicaID = -1
		q.MaxWaitMillis = 100
		q.MinBytes = 1
		q.MaxBytes = int32(k.maxBytes)
		q.IsolationLevel = 1
		p := kmsg.NewFetchRequestTopicPartition()
		p.Partition = 0
		p.FetchOffset = at
		p.PartitionMaxBytes = int32(k.maxBytes)
		q.Topics = []kmsg.FetchRequestTopic{{Topic: k.Topic, TopicID: k.topicID, Partitions: []kmsg.FetchRequestTopicPartition{p}}}
		raw, e := k.client.Broker(int(leader)).Request(ctx, q)
		if e != nil {
			return nil, Cursor{}, errors.New("KAFKA_TAIL_FETCH")
		}
		partition, e := k.fetchPartition(raw, "KAFKA_TAIL_RESPONSE", anchor != nil)
		if e != nil {
			return nil, Cursor{}, e
		}
		if partition.LogStartOffset > at || (transactional && partition.LastStableOffset < end) {
			return nil, Cursor{}, errors.New("KAFKA_REANCHOR_REQUIRED")
		}
		fp, next := kgo.ProcessFetchPartition(kgo.ProcessFetchPartitionOpts{Topic: k.Topic, Partition: 0, Offset: at, IsolationLevel: kgo.ReadCommitted(), KeepControlRecords: transactional}, partition, kgo.DefaultDecompressor(), nil)
		if fp.Err != nil {
			return nil, Cursor{}, errors.New("KAFKA_TAIL_PARTITION")
		}
		for _, record := range fp.Records {
			if record.Offset >= end {
				break
			}
			if transactional {
				if record.Offset < at || record.Offset <= lastRecordOffset {
					return nil, Cursor{}, errors.New("KAFKA_JOURNAL_INTERVAL_OFFSET")
				}
				lastRecordOffset = record.Offset
				if record.Attrs.IsControl() {
					if err := checkUnitTransactionMarker(assembler, producer, record); err != nil {
						return nil, Cursor{}, err
					}
					continue
				}
			}
			if anchor != nil && ctx.Err() != nil {
				return nil, Cursor{}, ctx.Err()
			}
			sawCommittedRecord = true
			frame, decodeError := DecodeFrame(record.Value)
			if decodeError != nil {
				return nil, Cursor{}, errors.New("KAFKA_FRAME_JSON")
			}
			if err := validateCheckpointHeader(record, frame); err != nil {
				return nil, Cursor{}, err
			}
			if anchor != nil && latest == nil && assembler.begin == nil && (record.Offset != start || frame.Kind != "BEGIN") {
				return nil, Cursor{}, errors.New("KAFKA_TAKEOVER_ANCHOR_POSITION")
			}
			if anchor == nil && assembler.begin == nil && frame.Kind != "BEGIN" && latest == nil && start != 0 {
				continue
			}
			if transactional {
				if err := checkUnitTransactionFrame(&producer, record, frame.Kind); err != nil {
					return nil, Cursor{}, err
				}
			}
			if frame.Kind == "BEGIN" {
				beginOffset = record.Offset
			}
			// Push clears the assembled buffer on a successful COMMIT.
			payload := assembler.data
			unit, e := assembler.Push(frame)
			if e != nil {
				return nil, Cursor{}, e
			}
			if unit != nil {
				cursor.Offset = record.Offset + 1
				position := UnitPosition{BeginOffset: beginOffset, Cursor: cursor}
				if err := qualifyTailUnit(latest, *unit, position, anchor); err != nil {
					return nil, Cursor{}, err
				}
				latest = unit
				if evidence != nil {
					*evidence = RecoveryEvidence{}
					if policy := recoveryPolicy(record, frame.PayloadSHA256); policy != "" {
						// Push transferred the backing storage when it reset.
						*evidence = RecoveryEvidence{Policy: policy, TopicID: k.TopicID(), Position: position, Payload: payload, PayloadSHA256: frame.PayloadSHA256}
					}
				}
				if observe != nil {
					if err := observe(unit, position, payload, frame.PayloadSHA256); err != nil {
						return nil, Cursor{}, err
					}
				}
			}
		}
		if next <= at {
			return nil, Cursor{}, errors.New("KAFKA_TAIL_NO_PROGRESS")
		}
		at = next
	}
	if assembler.begin != nil {
		return nil, Cursor{}, errors.New("KAFKA_INCOMPLETE_TRANSACTION_UNIT")
	}
	if latest == nil && anchor != nil {
		return nil, Cursor{}, errors.New("KAFKA_TAKEOVER_ANCHOR_MISSING")
	}
	// A failed first transaction can leave only aborted/control offsets. A
	// full scan from the origin can prove there are no committed frames.
	if latest == nil && end != low && (start != 0 || sawCommittedRecord) {
		return nil, Cursor{}, errors.New("KAFKA_TAIL_BASELINE_NOT_FOUND")
	}
	return latest, cursor, nil
}

func (k *Kafka) anchorScanStart(anchor TailAnchor, fullStart, end int64) (int64, error) {
	if k.topicID == ([16]byte{}) || anchor.TopicID != hex.EncodeToString(k.topicID[:]) ||
		anchor.Position.Cursor.Topic != k.Topic || anchor.Position.Cursor.Partition != 0 {
		return 0, errors.New("KAFKA_TAKEOVER_ANCHOR_TOPIC")
	}
	begin, next := anchor.Position.BeginOffset, anchor.Position.Cursor.Offset
	if begin <= fullStart || next <= begin || next > end {
		return 0, errors.New("KAFKA_TAKEOVER_ANCHOR_WINDOW")
	}
	return begin, nil
}

func qualifyTailUnit(previous *Unit, next Unit, position UnitPosition, anchor *TailAnchor) error {
	if previous != nil {
		return ValidateTailTransition(*previous, next)
	}
	if anchor != nil {
		if position != anchor.Position {
			return errors.New("KAFKA_TAKEOVER_ANCHOR_POSITION")
		}
		hash, err := next.CanonicalHash()
		if err != nil || hash != anchor.UnitHash {
			return errors.New("KAFKA_TAKEOVER_ANCHOR_HASH")
		}
	}
	return nil
}

// ValidateTailTransition checks adjacent complete units in the canonical Kafka journal.
func ValidateTailTransition(previous, next Unit) error {
	old, ref := previous.Snapshot.Reference, next.Snapshot.Reference
	if old.Block.ChainKey != ref.Block.ChainKey || ref.OwnerAssignmentVersion < old.OwnerAssignmentVersion ||
		ref.OwnerAssignmentVersion == old.OwnerAssignmentVersion && ref.OwnerService != old.OwnerService {
		return errors.New("JOURNAL_OWNER_MISMATCH")
	}
	if ref.JournalSeq == old.JournalSeq {
		a, errA := previous.CanonicalHash()
		b, errB := next.CanonicalHash()
		if errA != nil || errB != nil || a != b {
			return errors.New("KAFKA_TAIL_SEQUENCE_CONFLICT")
		}
		return nil
	}
	if ref.JournalSeq < old.JournalSeq || ref.WriterEpoch < old.WriterEpoch || ref.CanonicalEpoch < old.CanonicalEpoch {
		return errors.New("KAFKA_TAIL_FENCE_REGRESSION")
	}
	// A fresh baseline can recover from an earlier journal loss. Units
	// inside one generation must always advance the committed sequence by one.
	if next.Kind == "ONLINE_BASELINE_COMMIT" {
		if ref.OnlineGeneration <= old.OnlineGeneration {
			return errors.New("KAFKA_TAIL_GENERATION_MISMATCH")
		}
		return nil
	}
	if ref.OnlineGeneration != old.OnlineGeneration || ref.OwnerAssignmentVersion != old.OwnerAssignmentVersion {
		return errors.New("KAFKA_TAIL_GENERATION_MISMATCH")
	}
	if ref.JournalSeq-old.JournalSeq != 1 {
		return errors.New("JOURNAL_SEQUENCE_GAP")
	}
	if next.Kind == "REORG_BEGIN" {
		if ref.CanonicalEpoch-old.CanonicalEpoch != 1 || previous.Kind == "REORG_BEGIN" {
			return errors.New("KAFKA_TAIL_REORG_TRANSITION")
		}
	} else if ref.CanonicalEpoch != old.CanonicalEpoch ||
		(next.Kind == "REORG_COMMIT") != (previous.Kind == "REORG_BEGIN") ||
		previous.Kind == "ONLINE_SCOPE_REVOKED" {
		return errors.New("KAFKA_TAIL_REORG_TRANSITION")
	}
	return nil
}
