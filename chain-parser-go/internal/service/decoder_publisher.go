package service

import (
	"context"
	"errors"
	"time"

	"xone/chain-parser-go/internal/journal"
)

// Called under lifecycleMu. Keep failure reporting independent of canonical
// readiness and the optional raw offloader. Archive shutdown waits on actorWG.
func (s *Service) startDecoderPublisher(ctx context.Context) error {
	cfg := s.cfg.Config.Journal
	if cfg.Transport != "kafka" || len(s.rawSources) == 0 {
		return nil
	}
	for _, topic := range cfg.Kafka.Topics {
		if topic == journal.DecoderTopic {
			return errors.New("DECODER_CANONICAL_TOPIC_CONFLICT")
		}
	}
	transport, err := s.cfg.KafkaTLS()
	if err != nil {
		return err
	}
	producer, err := journal.NewDecoderProducer(cfg.Kafka.Brokers, transport)
	if err != nil {
		return err
	}
	s.actorWG.Add(1)
	go func() {
		defer s.actorWG.Done()
		defer producer.Close()
		ticker := time.NewTicker(5 * time.Second)
		defer ticker.Stop()
		for {
			for chain, recorder := range s.rawSources {
				if ctx.Err() != nil {
					return
				}
				batch, cancel := context.WithTimeout(ctx, 10*time.Second)
				err := recorder.archive.PublishDecoderFailures(batch, producer.Publish)
				cancel()
				if err != nil && ctx.Err() == nil {
					s.log.Event("warn", "decoder_deadletter_deferred", map[string]any{"chain_key": chain})
				}
			}
			select {
			case <-ctx.Done():
				return
			case <-ticker.C:
			}
		}
	}()
	return nil
}
