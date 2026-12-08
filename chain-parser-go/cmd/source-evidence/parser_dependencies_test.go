package main

import (
	"context"
	"encoding/json"
	"errors"
	"strings"
	"testing"
	"time"

	"xone/chain-parser-go/internal/control"
	"xone/chain-parser-go/internal/journal"
)

func TestDependencyCapturePairsProbesAndRetainsFailures(t *testing.T) {
	var kafkaRound, pgRound int
	kafkaStarted := make(chan struct{}, 1)
	postgresStarted := make(chan struct{}, 1)
	kafka := func(ctx context.Context) (journal.KafkaDependencyObservation, error) {
		kafkaRound++
		kafkaStarted <- struct{}{}
		select {
		case <-postgresStarted:
			return journal.KafkaDependencyObservation{LeaderID: int32(kafkaRound)}, nil
		case <-ctx.Done():
			return journal.KafkaDependencyObservation{}, ctx.Err()
		}
	}
	postgres := func(ctx context.Context) (control.PostgresDependencyObservation, error) {
		pgRound++
		postgresStarted <- struct{}{}
		select {
		case <-kafkaStarted:
			if pgRound == 2 {
				return control.PostgresDependencyObservation{}, errors.New("private connection detail")
			}
			return control.PostgresDependencyObservation{}, nil
		case <-ctx.Done():
			return control.PostgresDependencyObservation{}, ctx.Err()
		}
	}
	samples, err := collectDependencies(context.Background(), 3, time.Millisecond, time.Second, kafka, postgres)
	if err != nil || len(samples) != 3 {
		t.Fatalf("capture: %v, %v", samples, err)
	}
	for index, row := range samples {
		if row.Kafka.State == nil || row.Kafka.State.LeaderID != int32(index+1) || row.Kafka.Error != nil {
			t.Fatalf("Kafka probe %d: %+v", index, row.Kafka)
		}
		if index == 1 {
			if row.Postgres.State != nil || row.Postgres.Error == nil || *row.Postgres.Error != "EVIDENCE_DEPENDENCY_POSTGRES" {
				t.Fatalf("PostgreSQL failure: %+v", row.Postgres)
			}
		} else if row.Postgres.State == nil || row.Postgres.Error != nil {
			t.Fatalf("PostgreSQL probe %d: %+v", index, row.Postgres)
		}
		if index > 0 && row.Kafka.OffsetNS <= samples[index-1].Kafka.OffsetNS {
			t.Fatal("capture offsets did not advance")
		}
	}
	raw, err := json.Marshal(samples)
	if err != nil || strings.Contains(string(raw), "private connection detail") {
		t.Fatalf("capture encoded unsafe details: %v", err)
	}
}

func TestDependencyCaptureRejectsUnboundEventAndZeroCadence(t *testing.T) {
	for _, args := range [][]string{
		{"--config", "unused", "--chain", "evm:8453", "--event-id", "with space", "--nonce", strings.Repeat("a", 32),
			"--count", "2", "--interval-ms", "100", "--out", "unused"},
		{"--config", "unused", "--chain", "evm:8453", "--event-id", "event", "--nonce", strings.Repeat("a", 32),
			"--count", "2", "--interval-ms", "0", "--out", "unused"},
	} {
		if err := runParserDependencyObservation(args); err == nil || err.Error() != "EVIDENCE_DEPENDENCY_ARGUMENTS" {
			t.Fatalf("arguments: %v", err)
		}
	}
}
