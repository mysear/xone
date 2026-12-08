package main

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"flag"
	"io"
	"path/filepath"
	"reflect"
	"regexp"
	"time"

	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/journal"
)

var kafkaListenerName = regexp.MustCompile(`^[A-Z][A-Z0-9_-]{0,63}$`)

type parserKafkaTopologyTip struct {
	BeginOffset int64              `json:"begin_offset"`
	NextOffset  int64              `json:"next_offset"`
	Reference   domain.SnapshotRef `json:"reference"`
	UnitKind    string             `json:"unit_kind"`
	UnitSHA256  string             `json:"unit_sha256"`
}

type parserKafkaTopologyReceipt struct {
	Version           int                              `json:"version"`
	Scope             string                           `json:"scope"`
	ChainKey          string                           `json:"chain_key"`
	EventID           string                           `json:"event_id"`
	Nonce             string                           `json:"nonce"`
	TopicSHA256       string                           `json:"topic_sha256"`
	ObservationUnixNS [2]int64                         `json:"observation_unix_ns"`
	Topology          journal.KafkaTopologyObservation `json:"topology"`
	Tip               parserKafkaTopologyTip           `json:"tip"`
}

func runParserKafkaTopologyObservation(args []string) error {
	flags := flag.NewFlagSet("--observe-parser-kafka-topology", flag.ContinueOnError)
	flags.SetOutput(io.Discard)
	configPath := flags.String("config", "", "read-only Kafka connection configuration")
	chain := flags.String("chain", "", "exact Parser chain key")
	event := flags.String("event-id", "", "approved field recovery event ID")
	nonce := flags.String("nonce", "", "field recovery event nonce")
	listener := flags.String("controller-listener", "", "approved KRaft controller listener name")
	output := flags.String("out", "", "new Kafka topology receipt")
	if flags.Parse(args) != nil || flags.NArg() != 0 || *configPath == "" || *output == "" ||
		domain.ValidateChain(*chain) != nil || !dependencyEventID.MatchString(*event) ||
		!checkpointHex(*nonce, 16) || !kafkaListenerName.MatchString(*listener) {
		return errors.New("EVIDENCE_KAFKA_TOPOLOGY_ARGUMENTS")
	}
	config, err := readParserCheckpointConfig(*configPath)
	if err != nil {
		return err
	}
	if config.Kafka.ExpectedTopicID == "" || config.AllowPlaintext {
		return errors.New("EVIDENCE_KAFKA_TOPOLOGY_REQUIRES_TOPIC_ID_AND_TLS")
	}
	transport, err := config.kafkaTLS(filepath.Dir(*configPath))
	if err != nil || transport == nil {
		return errors.New("EVIDENCE_KAFKA_TOPOLOGY_REQUIRES_TOPIC_ID_AND_TLS")
	}
	ctx, cancel := context.WithTimeout(context.Background(), time.Duration(config.TimeoutMS)*time.Millisecond)
	defer cancel()
	start := time.Now()
	reader, err := config.openKafka(ctx, transport)
	if err != nil {
		return err
	}
	defer reader.Close()
	before, err := reader.ObserveTopology(ctx, *listener)
	if err != nil {
		return err
	}
	unit, position, _, err := reader.ObserveTail(ctx, func(*journal.Unit, journal.UnitPosition) error { return nil })
	if err != nil {
		return err
	}
	if unit == nil || unit.Snapshot.Reference.Block.ChainKey != *chain || !isParserCheckpointUnitKind(unit.Kind) {
		return errors.New("EVIDENCE_KAFKA_TOPOLOGY_TIP")
	}
	unitSHA256, err := unit.CanonicalHash()
	if err != nil {
		return err
	}
	after, err := reader.ObserveTopology(ctx, *listener)
	if err != nil {
		return err
	}
	if after.Quorum.HighWatermark < before.Quorum.HighWatermark {
		return errors.New("EVIDENCE_KAFKA_TOPOLOGY_CHANGED")
	}
	before.Quorum.HighWatermark = after.Quorum.HighWatermark
	if len(before.Quorum.Voters) == len(after.Quorum.Voters) {
		for i := range before.Quorum.Voters {
			before.Quorum.Voters[i].LogEndOffset = after.Quorum.Voters[i].LogEndOffset
			before.Quorum.Voters[i].LastCaughtUpUnixMS = after.Quorum.Voters[i].LastCaughtUpUnixMS
		}
	}
	if !reflect.DeepEqual(before, after) {
		return errors.New("EVIDENCE_KAFKA_TOPOLOGY_CHANGED")
	}
	end := time.Now()
	if start.UnixNano() <= 0 || end.UnixNano() < start.UnixNano() || ctx.Err() != nil {
		return errors.New("EVIDENCE_KAFKA_TOPOLOGY_CLOCK")
	}
	topicSHA256 := sha256.Sum256([]byte(config.Kafka.Topic))
	receipt := parserKafkaTopologyReceipt{
		Version: 1, Scope: "PARSER_KAFKA_TOPOLOGY_TAIL", ChainKey: *chain, EventID: *event, Nonce: *nonce,
		TopicSHA256: hex.EncodeToString(topicSHA256[:]), ObservationUnixNS: [2]int64{start.UnixNano(), end.UnixNano()},
		Topology: after, Tip: parserKafkaTopologyTip{BeginOffset: position.BeginOffset, NextOffset: position.Cursor.Offset,
			Reference: unit.Snapshot.Reference, UnitKind: unit.Kind, UnitSHA256: unitSHA256},
	}
	data, err := json.Marshal(receipt)
	if err != nil || len(data) >= 2<<20 {
		return errors.New("EVIDENCE_KAFKA_TOPOLOGY_ENCODING")
	}
	return writeNew(*output, append(data, '\n'))
}
