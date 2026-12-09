package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"flag"
	"io"
	"os"
	"path/filepath"
	"strings"
	"time"

	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/journal"
)

type solanaRetainedPairObservation struct {
	Version           int                  `json:"version"`
	Scope             string               `json:"scope"`
	TopicID           string               `json:"topic_id"`
	TopicSHA256       string               `json:"topic_sha256"`
	Partition         int32                `json:"partition"`
	ObservationUnixMS [2]int64             `json:"observation_unix_ms"`
	Units             [2]parserJournalUnit `json:"units"`
}

func runSolanaRetainedPairObservation(args []string) error {
	flags := flag.NewFlagSet("--observe-solana-retained-pair", flag.ContinueOnError)
	flags.SetOutput(io.Discard)
	configFile := flags.String("config", "", "read-only Kafka configuration with the approved topic UUID")
	references := flags.String("references", "", "two exact Solana SnapshotRefs as a JSON array")
	output := flags.String("out", "", "new observation output directory")
	if flags.Parse(args) != nil || flags.NArg() != 0 || *configFile == "" || *references == "" || *output == "" {
		return errors.New("EVIDENCE_SOLANA_RETAINED_PAIR_ARGUMENTS")
	}
	if _, err := os.Lstat(*output); !errors.Is(err, os.ErrNotExist) {
		return errors.New("EVIDENCE_OUTPUT_EXISTS_OR_UNAVAILABLE")
	}
	config, err := readParserCheckpointConfig(*configFile)
	if err != nil {
		return err
	}
	if config.Kafka.ExpectedTopicID == "" || config.Kafka.ExpectedTopicID == strings.Repeat("0", 32) {
		return errors.New("EVIDENCE_SOLANA_RETAINED_PAIR_TOPIC_ID_REQUIRED")
	}
	raw, err := readParserCheckpointFile(*references, 32<<10)
	if err != nil {
		return err
	}
	refs, err := parseSolanaPairReferences(raw)
	if err != nil {
		return err
	}
	report, units, err := observeSolanaRetainedPair(config, filepath.Dir(*configFile), refs)
	if err != nil {
		return err
	}
	data, err := json.Marshal(report)
	if err != nil {
		return errors.New("EVIDENCE_SOLANA_RETAINED_PAIR_ENCODING")
	}
	return writeSolanaRetainedPair(*output, units, append(data, '\n'))
}

func readSolanaPairReference(ref domain.SnapshotRef) bool {
	if domain.ValidateChain(ref.Block.ChainKey) != nil || !strings.HasPrefix(ref.Block.ChainKey, "solana:") ||
		ref.OwnerService != "chain-parser-rust" || ref.OwnerAssignmentVersion == 0 || ref.SchemaVersion != domain.SchemaVersion ||
		ref.CanonicalEpoch == 0 || ref.WriterEpoch == 0 || ref.OnlineGeneration == 0 || ref.JournalSeq == 0 ||
		ref.Block.Number == 0 || ref.Block.TimestampMS == 0 || ref.Block.Hash == ref.Block.ParentHash {
		return false
	}
	proto, err := domain.RefToProto(ref)
	if err != nil {
		return false
	}
	canonical, err := domain.RefFromProto(proto)
	return err == nil && canonical == ref
}

func parseSolanaPairReferences(raw []byte) ([2]domain.SnapshotRef, error) {
	var refs []domain.SnapshotRef
	invalid := errors.New("EVIDENCE_SOLANA_RETAINED_PAIR_REFERENCES")
	if !decodeEvidenceJSON(raw, &refs) || len(refs) != 2 ||
		!readSolanaPairReference(refs[0]) || !readSolanaPairReference(refs[1]) {
		return [2]domain.SnapshotRef{}, invalid
	}
	before, after := refs[0], refs[1]
	if before.Block.ChainKey != after.Block.ChainKey || before.OwnerAssignmentVersion != after.OwnerAssignmentVersion ||
		before.CanonicalEpoch != after.CanonicalEpoch || before.JournalSeq >= after.JournalSeq ||
		before.WriterEpoch > after.WriterEpoch || before.OnlineGeneration > after.OnlineGeneration ||
		before.Block.Number >= after.Block.Number || before.Block.TimestampMS > after.Block.TimestampMS {
		return [2]domain.SnapshotRef{}, invalid
	}
	return [2]domain.SnapshotRef{before, after}, nil
}

func solanaRetainedServingKind(kind string) bool {
	return kind == "ONLINE_BASELINE_COMMIT" || kind == "BLOCK_COMMIT"
}

type solanaPairAnchor struct {
	position journal.UnitPosition
	kind     string
	digest   string
}

func observeSolanaRetainedPair(config parserCheckpointConfig, directory string, refs [2]domain.SnapshotRef) (solanaRetainedPairObservation, [2][]byte, error) {
	var report solanaRetainedPairObservation
	var bodies [2][]byte
	kafkaTLS, err := config.kafkaTLS(directory)
	if err != nil {
		return report, bodies, err
	}
	ctx, cancel := context.WithTimeout(context.Background(), time.Duration(config.TimeoutMS)*time.Millisecond)
	defer cancel()
	started := time.Now().UnixMilli()
	reader, err := config.openKafka(ctx, kafkaTLS)
	if err != nil {
		return report, bodies, err
	}
	defer reader.Close()
	topicID := reader.TopicID()
	var pins [2]solanaPairAnchor
	_, _, _, err = reader.ObserveTail(ctx, func(unit *journal.Unit, position journal.UnitPosition) error {
		for index, ref := range refs {
			if unit.Snapshot.Reference.JournalSeq != ref.JournalSeq {
				continue
			}
			if unit.Snapshot.Reference != ref || !solanaRetainedServingKind(unit.Kind) || pins[index].digest != "" {
				return errors.New("EVIDENCE_SOLANA_RETAINED_PAIR_ANCHOR")
			}
			digest, err := unit.CanonicalHash()
			if err != nil {
				return err
			}
			pins[index] = solanaPairAnchor{position: position, kind: unit.Kind, digest: digest}
		}
		return nil
	})
	if err != nil {
		return report, bodies, err
	}
	first, second := pins[0], pins[1]
	if first.digest == "" || second.digest == "" || first.position.BeginOffset < 0 ||
		first.position.Cursor.Topic != config.Kafka.Topic || second.position.Cursor.Topic != config.Kafka.Topic ||
		first.position.Cursor.Partition != 0 || second.position.Cursor.Partition != 0 ||
		first.position.Cursor.Offset > second.position.BeginOffset ||
		second.position.Cursor.Offset-first.position.BeginOffset > int64(config.Kafka.MaxTailRecords) {
		return report, bodies, errors.New("EVIDENCE_SOLANA_RETAINED_PAIR_BOUNDS")
	}
	start := journal.Cursor{Topic: config.Kafka.Topic, Partition: 0, Offset: first.position.BeginOffset}
	ended := false
	var previous *journal.Unit
	producers := solanaPairProducers{epochs: make(map[int64]int16)}
	err = reader.ObserveCommittedIntervalPayloads(ctx, start, second.position.Cursor.Offset, func(unit journal.Unit, position journal.UnitPosition, producer journal.UnitProducer, raw []byte, commitSHA string) error {
		if ended {
			return errors.New("EVIDENCE_SOLANA_RETAINED_PAIR_ANCHOR")
		}
		if previous != nil {
			if err := validateSolanaPairTransition(*previous, unit); err != nil {
				return err
			}
		}
		if err := producers.observe(unit.Snapshot.Reference.WriterEpoch, producer); err != nil {
			return err
		}
		index := -1
		if previous == nil {
			index = 0
		} else if position.Cursor.Offset == second.position.Cursor.Offset {
			index = 1
		}
		if index >= 0 {
			row, err := matchSolanaPairAnchor(unit, position, producer, refs[index], pins[index], raw, commitSHA, config.Kafka.MaxPayloadBytes)
			if err != nil {
				return err
			}
			bodies[index], report.Units[index] = raw, row
			ended = index == 1
		}
		previous = &unit
		return nil
	})
	if err != nil {
		return report, bodies, err
	}
	finished := time.Now().UnixMilli()
	if !ended || reader.TopicID() != topicID || finished < started || ctx.Err() != nil {
		return report, bodies, errors.New("EVIDENCE_SOLANA_RETAINED_PAIR_CHANGED")
	}
	topicHash := sha256.Sum256([]byte(config.Kafka.Topic))
	report.Version = 2
	report.Scope = "SOLANA_RETAINED_COMMITTED_PAIR"
	report.TopicID = topicID
	report.TopicSHA256 = hex.EncodeToString(topicHash[:])
	report.ObservationUnixMS = [2]int64{started, finished}
	return report, bodies, nil
}

func matchSolanaPairAnchor(unit journal.Unit, position journal.UnitPosition, producer journal.UnitProducer, ref domain.SnapshotRef, pin solanaPairAnchor, raw []byte, commitSHA string, maxBytes int) (parserJournalUnit, error) {
	var empty parserJournalUnit
	if position != pin.position || unit.Kind != pin.kind || unit.Snapshot.Reference != ref {
		return empty, errors.New("EVIDENCE_SOLANA_RETAINED_PAIR_ANCHOR")
	}
	if commitSHA != pin.digest {
		return empty, errors.New("EVIDENCE_SOLANA_RETAINED_PAIR_DIGEST")
	}
	if err := verifySolanaJournalPayload(unit, raw, commitSHA, maxBytes); err != nil {
		return empty, err
	}
	return parserJournalUnit{
		BeginOffset: position.BeginOffset, NextOffset: position.Cursor.Offset, Reference: ref, UnitKind: unit.Kind,
		UnitSHA256: commitSHA, CommitPayloadSHA256: commitSHA, ProducerID: producer.ID, ProducerEpoch: producer.Epoch,
	}, nil
}

func verifySolanaJournalPayload(unit journal.Unit, raw []byte, commitSHA string, maxBytes int) error {
	if len(raw) == 0 || len(raw) > maxBytes {
		return errors.New("EVIDENCE_PARSER_CHECKPOINT_UNIT_LIMIT")
	}
	if !sourceEvidenceDigestMatches(raw, commitSHA) {
		return errors.New("EVIDENCE_SOLANA_JOURNAL_PAYLOAD_CHECKSUM")
	}
	canonical, err := journal.EncodeUnit(unit)
	if err != nil {
		return err
	}
	if !bytes.Equal(canonical, raw) {
		return errors.New("EVIDENCE_SOLANA_JOURNAL_PAYLOAD_NOT_CANONICAL")
	}
	return nil
}

func validateSolanaPairTransition(previous, next journal.Unit) error {
	old, ref := previous.Snapshot.Reference, next.Snapshot.Reference
	if ref.JournalSeq <= old.JournalSeq || ref.JournalSeq-old.JournalSeq != 1 ||
		ref.OwnerService != old.OwnerService || ref.OwnerAssignmentVersion != old.OwnerAssignmentVersion ||
		ref.CanonicalEpoch != old.CanonicalEpoch || ref.SchemaVersion != old.SchemaVersion ||
		(!solanaRetainedServingKind(next.Kind) && next.Kind != "ONLINE_SCOPE_REVOKED") {
		return errors.New("EVIDENCE_SOLANA_RETAINED_PAIR_TRANSITION")
	}
	if err := journal.ValidateTailTransition(previous, next); err != nil {
		return err
	}
	if next.Kind == "ONLINE_SCOPE_REVOKED" {
		old.JournalSeq = ref.JournalSeq
		if ref != old || previous.Kind == "ONLINE_SCOPE_REVOKED" {
			return errors.New("EVIDENCE_SOLANA_RETAINED_PAIR_REVOCATION")
		}
		return nil
	}
	if next.Kind == "BLOCK_COMMIT" && (ref.WriterEpoch != old.WriterEpoch || ref.ScopeHash != old.ScopeHash ||
		ref.AdapterSetHash != old.AdapterSetHash) {
		return errors.New("EVIDENCE_SOLANA_RETAINED_PAIR_TRANSITION")
	}
	if next.Kind == "ONLINE_BASELINE_COMMIT" && ref.Block == old.Block {
		return nil // A new admitted scope can reanchor on the same final Bank.
	}
	if ref.Block.Number <= old.Block.Number || ref.Block.ParentHash != old.Block.Hash ||
		ref.Block.TimestampMS < old.Block.TimestampMS {
		return errors.New("EVIDENCE_SOLANA_RETAINED_PAIR_BANK_CONTINUITY")
	}
	return nil
}

type solanaPairProducers struct {
	writer uint64
	last   journal.UnitProducer
	epochs map[int64]int16
}

func (s *solanaPairProducers) observe(writer uint64, producer journal.UnitProducer) error {
	invalid := errors.New("EVIDENCE_SOLANA_RETAINED_PAIR_PRODUCER")
	if producer.ID < 0 || producer.Epoch < 0 || writer == 0 || writer < s.writer {
		return invalid
	}
	if s.writer == writer {
		if s.last != producer {
			return invalid
		}
		return nil
	}
	if older, seen := s.epochs[producer.ID]; seen && producer.Epoch <= older {
		return invalid
	}
	s.epochs[producer.ID] = producer.Epoch
	s.writer, s.last = writer, producer
	return nil
}

func writeSolanaRetainedPair(directory string, units [2][]byte, receipt []byte) error {
	if err := os.Mkdir(directory, 0700); err != nil {
		return errors.New("EVIDENCE_OUTPUT_EXISTS_OR_UNAVAILABLE")
	}
	names := [...]string{"first.pb", "second.pb", "receipt.json"}
	output := [...][]byte{units[0], units[1], receipt}
	for index, name := range names {
		if err := writeNew(filepath.Join(directory, name), output[index]); err != nil {
			for _, created := range names[:index+1] {
				_ = os.Remove(filepath.Join(directory, created))
			}
			_ = os.Remove(directory)
			return err
		}
	}
	return nil
}
