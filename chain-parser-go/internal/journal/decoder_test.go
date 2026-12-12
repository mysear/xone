package journal

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"testing"
	"time"

	"github.com/twmb/franz-go/pkg/kerr"
	"github.com/twmb/franz-go/pkg/kgo"
	"github.com/twmb/franz-go/pkg/kmsg"
	"xone/chain-parser-go/internal/ingest"
)

func TestDecoderProducerKafkaRoundTrip(t *testing.T) {
	broker := os.Getenv("XONE_TEST_KAFKA_BROKER")
	if broker == "" {
		t.Skip("requires an isolated XONE_TEST_KAFKA_BROKER")
	}
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	client, err := kgo.NewClient(kgo.SeedBrokers(broker), kgo.ConsumeTopics(DecoderTopic), kgo.ConsumeResetOffset(kgo.NewOffset().AtStart()))
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()
	create := kmsg.NewPtrCreateTopicsRequest()
	create.Topics = []kmsg.CreateTopicsRequestTopic{{Topic: DecoderTopic, NumPartitions: 1, ReplicationFactor: 1}}
	result, err := create.RequestWith(ctx, client)
	if err != nil || len(result.Topics) != 1 {
		t.Fatalf("create decoder topic: %v", err)
	}
	if code := result.Topics[0].ErrorCode; code != 0 && code != kerr.TopicAlreadyExists.Code {
		t.Fatal(kerr.ErrorForCode(code))
	}
	producer, err := NewDecoderProducer([]string{broker}, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer producer.Close()
	a, err := ingest.OpenArchive(t.TempDir(), ingest.ArchiveLimits{MaxBytes: 4 << 20, MaxRecords: 1000, MaxRecordBytes: 4096})
	if err != nil {
		t.Fatal(err)
	}
	defer a.Close()
	ref, err := a.Put(ingest.Owner{Chain: "evm:1", Height: 8, Hash: fmt.Sprintf("fixture-%d", time.Now().UnixNano()), ProviderID: "test"}, []byte("fixture"))
	if err != nil {
		t.Fatal(err)
	}
	incident, err := a.QuarantineIncident(ingest.DeadLetter{Raw: ref, Stage: "decode", Code: "UNKNOWN", Scope: "pool"})
	if err != nil {
		t.Fatal(err)
	}
	if err := a.PublishDecoderFailures(ctx, producer.Publish); err != nil {
		t.Fatal(err)
	}
	for ctx.Err() == nil {
		fetch := client.PollFetches(ctx)
		if errs := fetch.Errors(); len(errs) != 0 {
			t.Fatal(errs)
		}
		for _, record := range fetch.Records() {
			if string(record.Key) != "evm:1/"+incident.ID {
				continue
			}
			var event ingest.DecoderFailure
			if err := json.Unmarshal(record.Value, &event); err != nil || event.EventID != incident.ID || event.RawObject != ref.ID+".raw" || event.Digest != ref.Digest || event.Code != "UNKNOWN" {
				t.Fatal("invalid decoder event", err)
			}
			return
		}
	}
	t.Fatal(ctx.Err())
}
