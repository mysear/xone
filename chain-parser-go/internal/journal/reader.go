package journal

import (
	"context"
	"crypto/tls"
	"errors"

	"github.com/twmb/franz-go/pkg/kgo"
	"github.com/twmb/franz-go/pkg/kmsg"
)

// Reader has no publication or producer-fencing interface. It reads complete
// units from an exact committed cursor, never skips retention gaps or chunks.
type Reader struct{ k *Kafka }

func OpenReadOnly(ctx context.Context, brokers []string, topic string, maxBytes, maxRecords int, transport ...*tls.Config) (*Reader, error) {
	if topic == "" || len(brokers) == 0 || maxBytes < 1024 || maxBytes > 64<<20 || maxRecords < 3 || maxRecords > 100000 {
		return nil, errors.New("ANALYTICS_READER_LIMIT")
	}
	opts, e := brokerOptions(brokers, transport)
	if e != nil {
		return nil, e
	}
	client, e := kgo.NewClient(opts...)
	if e != nil {
		return nil, errors.New("KAFKA_CLIENT_CONFIG")
	}
	k := &Kafka{client: client, Topic: topic, maxBytes: maxBytes, maxTail: maxRecords}
	if _, e = k.leader(ctx); e != nil {
		client.Close()
		return nil, e
	}
	return &Reader{k: k}, nil
}
func (r *Reader) Close()          { r.k.Close() }
func (r *Reader) TopicID() string { return r.k.TopicID() }

// RequireTopicID prohibits name-only fetches for durable recovery checkpoints.
func (r *Reader) RequireTopicID() error {
	return r.k.RequireTopicID()
}

// UnitPosition identifies both physical endpoints of a complete journal unit.
type UnitPosition struct {
	BeginOffset int64
	Cursor      Cursor
}

// UnitProducer identifies the Kafka record-batch producer of a complete Unit.
type UnitProducer struct {
	ID    int64
	Epoch int16
}

// ObserveTail shares writer fencing's bounded read_committed scan. Its caller
// can distinguish a cut unit from a missing unit fully inside the scanned range.
func (r *Reader) ObserveTail(ctx context.Context, observe func(*Unit, UnitPosition) error) (*Unit, UnitPosition, int64, error) {
	var latest UnitPosition
	var start int64
	unit, _, err := r.k.tail(ctx, func(unit *Unit, position UnitPosition) error {
		latest = position
		return observe(unit, position)
	}, &start, nil)
	return unit, latest, start, err
}

// ObserveTailPayloads supplies the original Unit bytes and verified COMMIT
// digest from one bounded read_committed scan of transactional Units.
func (r *Reader) ObserveTailPayloads(ctx context.Context, observe func(*Unit, UnitPosition, []byte, string) error) (*Unit, UnitPosition, int64, error) {
	if err := r.RequireTopicID(); err != nil {
		return nil, UnitPosition{}, 0, err
	}
	var latest UnitPosition
	var start int64
	unit, _, err := r.k.tailPayloads(ctx, func(unit *Unit, position UnitPosition, payload []byte, sha string) error {
		latest = position
		return observe(unit, position, payload, sha)
	}, &start, nil, true, nil)
	return unit, latest, start, err
}

func (r *Reader) Consume(ctx context.Context, cursor Cursor, apply func(Unit, Cursor) error) error {
	return r.ConsumePositioned(ctx, cursor, func(unit Unit, position UnitPosition) error {
		return apply(unit, position.Cursor)
	})
}

func (r *Reader) ConsumePositioned(ctx context.Context, cursor Cursor, apply func(Unit, UnitPosition) error) error {
	return r.consumePositioned(ctx, cursor, nil, func(unit Unit, position UnitPosition, _ UnitProducer, _ []byte, _ string) error {
		return apply(unit, position)
	})
}

// ObserveCommittedInterval reads exactly [cursor.Offset, end) from one topic ID.
// Both bounds must delimit complete transactional Units present under READ_COMMITTED.
func (r *Reader) ObserveCommittedInterval(ctx context.Context, cursor Cursor, end int64, observe func(Unit, UnitPosition, UnitProducer) error) error {
	return r.ObserveCommittedIntervalPayloads(ctx, cursor, end, func(unit Unit, position UnitPosition, producer UnitProducer, _ []byte, _ string) error {
		return observe(unit, position, producer)
	})
}

// ObserveCommittedIntervalPayloads also supplies the original Unit bytes and
// COMMIT frame SHA-256 after the assembler verifies their integrity and identity.
// The callback must treat the payload as read-only.
func (r *Reader) ObserveCommittedIntervalPayloads(ctx context.Context, cursor Cursor, end int64, observe func(Unit, UnitPosition, UnitProducer, []byte, string) error) error {
	if end <= cursor.Offset {
		return errors.New("KAFKA_JOURNAL_INTERVAL_BOUNDS")
	}
	if err := r.RequireTopicID(); err != nil {
		return err
	}
	return r.consumePositioned(ctx, cursor, &end, observe)
}

func (r *Reader) consumePositioned(ctx context.Context, cursor Cursor, requestedEnd *int64, apply func(Unit, UnitPosition, UnitProducer, []byte, string) error) error {
	k := r.k
	if cursor.Topic != k.Topic || cursor.Partition != 0 || cursor.Offset < 0 {
		return errors.New("ANALYTICS_CURSOR_IDENTITY")
	}
	leader, e := k.leader(ctx)
	if e != nil {
		return e
	}
	low, e := k.offset(ctx, leader, -2)
	if e != nil {
		return e
	}
	end, e := k.offset(ctx, leader, -1)
	if e != nil {
		return e
	}
	if cursor.Offset < low {
		return errors.New("ANALYTICS_RETENTION_GAP")
	}
	strict := requestedEnd != nil
	if strict {
		if *requestedEnd > end {
			return errors.New("KAFKA_JOURNAL_INTERVAL_NOT_COMMITTED")
		}
		end = *requestedEnd
	}
	if cursor.Offset > end || end-cursor.Offset > int64(k.maxTail) {
		return errors.New("ANALYTICS_TAIL_LIMIT")
	}
	at := cursor.Offset
	a := NewAssembler(k.maxBytes)
	var beginOffset int64
	var producer UnitProducer
	lastRecordOffset := cursor.Offset - 1
	var lastUnitEnd int64
	for at < end {
		if ctx.Err() != nil {
			return errors.New("ANALYTICS_READ_DEADLINE")
		}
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
			return errors.New("ANALYTICS_FETCH")
		}
		partition, e := k.fetchPartition(raw, "ANALYTICS_FETCH_RESPONSE", false)
		if e != nil {
			return e
		}
		if partition.LogStartOffset > at {
			return errors.New("ANALYTICS_RETENTION_GAP")
		}
		if strict && (partition.LogStartOffset < 0 || partition.LogStartOffset > cursor.Offset || partition.LastStableOffset < end) {
			return errors.New("KAFKA_JOURNAL_INTERVAL_WATERMARK_CHANGED")
		}
		fp, next := kgo.ProcessFetchPartition(kgo.ProcessFetchPartitionOpts{Topic: k.Topic, Partition: 0, Offset: at, IsolationLevel: kgo.ReadCommitted(), KeepControlRecords: strict}, partition, kgo.DefaultDecompressor(), nil)
		if fp.Err != nil {
			return errors.New("ANALYTICS_FETCH_PARTITION")
		}
		for _, record := range fp.Records {
			if record.Offset >= end {
				break
			}
			if strict && record.Attrs.IsControl() {
				if err := checkUnitTransactionMarker(a, producer, record); err != nil {
					return err
				}
				continue
			}
			f, e := DecodeFrame(record.Value)
			if e != nil {
				return e
			}
			if err := validateCheckpointHeader(record, f); err != nil {
				return err
			}
			if strict {
				if record.Offset < at || record.Offset <= lastRecordOffset ||
					lastRecordOffset < cursor.Offset && (record.Offset != cursor.Offset || f.Kind != "BEGIN") {
					return errors.New("KAFKA_JOURNAL_INTERVAL_OFFSET")
				}
				lastRecordOffset = record.Offset
				if err := checkUnitTransactionFrame(&producer, record, f.Kind); err != nil {
					return err
				}
			}
			if f.Kind == "BEGIN" {
				beginOffset = record.Offset
			}
			// Push clears the assembled buffer on a successful COMMIT.
			payload := a.data
			unit, e := a.Push(f)
			if e != nil {
				return e
			}
			if unit != nil {
				position := UnitPosition{BeginOffset: beginOffset, Cursor: Cursor{Topic: k.Topic, Partition: 0, Offset: record.Offset + 1}}
				lastUnitEnd = position.Cursor.Offset
				if e = apply(*unit, position, producer, payload, f.PayloadSHA256); e != nil {
					return e
				}
			}
		}
		if next <= at {
			return errors.New("ANALYTICS_FETCH_NO_PROGRESS")
		}
		at = next
	}
	if a.begin != nil {
		return errors.New("ANALYTICS_INCOMPLETE_UNIT")
	}
	if strict {
		if lastUnitEnd != end {
			return errors.New("KAFKA_JOURNAL_INTERVAL_OFFSET")
		}
		return k.checkCommittedIntervalWatermarks(ctx, cursor.Offset, end)
	}
	return nil
}

func checkUnitTransactionMarker(assembler *Assembler, producer UnitProducer, record *kgo.Record) error {
	// Kafka control markers delimit transactions even when the producer ID and
	// epoch are unchanged. A marker cannot cut through one application Unit.
	if assembler.begin != nil && record.ProducerID == producer.ID {
		return errors.New("KAFKA_JOURNAL_UNIT_CROSSES_TRANSACTION")
	}
	return nil
}

func checkUnitTransactionFrame(producer *UnitProducer, record *kgo.Record, kind string) error {
	if !record.Attrs.IsTransactional() || record.ProducerID < 0 || record.ProducerEpoch < 0 {
		return errors.New("KAFKA_JOURNAL_INTERVAL_NOT_TRANSACTIONAL")
	}
	actual := UnitProducer{ID: record.ProducerID, Epoch: record.ProducerEpoch}
	if kind == "BEGIN" {
		*producer = actual
	} else if actual != *producer {
		return errors.New("KAFKA_JOURNAL_INTERVAL_PRODUCER_CONFLICT")
	}
	return nil
}

func (k *Kafka) checkCommittedIntervalWatermarks(ctx context.Context, begin, end int64) error {
	leader, err := k.leader(ctx)
	if err != nil {
		return err
	}
	low, err := k.offset(ctx, leader, -2)
	if err != nil {
		return err
	}
	stable, err := k.offset(ctx, leader, -1)
	if err != nil {
		return err
	}
	if begin < low || stable < end {
		return errors.New("KAFKA_JOURNAL_INTERVAL_WATERMARK_CHANGED")
	}
	return nil
}
