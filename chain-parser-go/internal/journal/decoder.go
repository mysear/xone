package journal

import (
	"context"
	"crypto/tls"
	"time"

	"github.com/twmb/franz-go/pkg/kgo"
)

const DecoderTopic = "deadletter.decoder.v1"

// The diagnostic producer does not participate in canonical transactions.
type DecoderProducer struct{ client *kgo.Client }

func NewDecoderProducer(brokers []string, transport *tls.Config) (*DecoderProducer, error) {
	options, err := brokerOptions(brokers, []*tls.Config{transport})
	if err != nil {
		return nil, err
	}
	client, err := kgo.NewClient(append(options, kgo.RequiredAcks(kgo.AllISRAcks()), kgo.RecordDeliveryTimeout(10*time.Second), kgo.MaxBufferedRecords(16))...)
	if err != nil {
		return nil, err
	}
	return &DecoderProducer{client: client}, nil
}

func (p *DecoderProducer) Publish(ctx context.Context, key string, body []byte) error {
	// Idempotent production can outlive the delivery timeout if the broker
	// outcome is ambiguous. Bound the worker wait and leave the key pending.
	done := make(chan error, 1)
	p.client.Produce(ctx, &kgo.Record{Topic: DecoderTopic, Key: []byte(key), Value: body}, func(_ *kgo.Record, err error) { done <- err })
	select {
	case err := <-done:
		return err
	case <-ctx.Done():
		return ctx.Err()
	}
}

func (p *DecoderProducer) Close() { p.client.Close() }
