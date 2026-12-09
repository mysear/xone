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

const parserJournalPayloadVersion = 3

type parserJournalUnit struct {
	BeginOffset         int64              `json:"begin_offset"`
	NextOffset          int64              `json:"next_offset"`
	Reference           domain.SnapshotRef `json:"reference"`
	UnitKind            string             `json:"unit_kind"`
	UnitSHA256          string             `json:"unit_sha256"`
	CommitPayloadSHA256 string             `json:"commit_payload_sha256,omitempty"`
	ProducerID          int64              `json:"producer_id"`
	ProducerEpoch       int16              `json:"producer_epoch"`
}

type parserJournalObservation struct {
	Version             int                 `json:"version"`
	Scope               string              `json:"scope"`
	TopicID             string              `json:"topic_id"`
	TopicSHA256         string              `json:"topic_sha256"`
	Partition           int32               `json:"partition"`
	OldCheckpointSHA256 string              `json:"old_checkpoint_sha256"`
	NewCheckpointSHA256 string              `json:"new_checkpoint_sha256"`
	ObservationUnixMS   [2]int64            `json:"observation_unix_ms"`
	Units               []parserJournalUnit `json:"units"`
}

func runParserJournalObservation(args []string) error {
	flags := flag.NewFlagSet("--observe-parser-journal", flag.ContinueOnError)
	flags.SetOutput(io.Discard)
	configFile := flags.String("config", "", "read-only Kafka connection configuration")
	oldFile := flags.String("old-checkpoint", "", "observed Parser checkpoint at the beginning")
	newFile := flags.String("new-checkpoint", "", "observed Parser checkpoint at the end")
	output := flags.String("out", "", "new committed journal interval observation file")
	unitsOut := flags.String("units-out", "", "new directory of original committed journal units")
	if flags.Parse(args) != nil || flags.NArg() != 0 || *configFile == "" || *oldFile == "" || *newFile == "" || *output == "" {
		return errors.New("EVIDENCE_PARSER_JOURNAL_ARGUMENTS")
	}
	config, err := readParserCheckpointConfig(*configFile)
	if err != nil {
		return err
	}
	old, oldSHA, err := readJournalIntervalCheckpoint(*oldFile)
	if err != nil {
		return err
	}
	newer, newerSHA, err := readJournalIntervalCheckpoint(*newFile)
	if err != nil {
		return err
	}
	var export func(uint64, []byte) error
	var bundle *parserJournalUnitExport
	var published bool
	if *unitsOut != "" {
		// The interval file is separate from the directory of exact unit files.
		if parent, err := os.Stat(filepath.Dir(*output)); err != nil || !parent.IsDir() {
			return errors.New("EVIDENCE_OUTPUT")
		}
		bundle, err = newParserJournalUnitExport(*unitsOut)
		if err != nil {
			return err
		}
		defer func() {
			if !published {
				bundle.rollback()
			}
		}()
		export = bundle.write
	}
	report, err := observeParserJournal(config, filepath.Dir(*configFile), old, newer, export)
	if err != nil {
		return err
	}
	report.OldCheckpointSHA256, report.NewCheckpointSHA256 = oldSHA, newerSHA
	data, err := json.Marshal(report)
	if err != nil {
		return errors.New("EVIDENCE_PARSER_JOURNAL_ENCODING")
	}
	if bundle != nil {
		if err := bundle.syncParent(); err != nil {
			return err
		}
	}
	if err := writeNew(*output, append(data, '\n')); err != nil {
		return err
	}
	published = true
	return nil
}

func readJournalIntervalCheckpoint(path string) (parserCheckpointObservation, string, error) {
	var checkpoint parserCheckpointObservation
	data, err := readParserCheckpointFile(path, 32<<10)
	if err != nil || !decodeEvidenceJSON(data, &checkpoint) || checkpoint.Version < 1 || checkpoint.Version > parserCheckpointPayloadVersion ||
		(checkpoint.Version == parserCheckpointPayloadVersion && checkpoint.CommitPayloadSHA256 != checkpoint.UnitSHA256) ||
		(checkpoint.Version != parserCheckpointPayloadVersion && checkpoint.CommitPayloadSHA256 != "") ||
		checkpoint.Scope != "PARSER_COMMITTED_CHECKPOINT" || checkpoint.Partition != 0 ||
		checkpoint.BeginOffset < 0 || checkpoint.NextOffset <= checkpoint.BeginOffset ||
		!checkpointHex(checkpoint.TopicID, 16) || !checkpointHex(checkpoint.TopicSHA256, 32) ||
		!checkpointHex(checkpoint.HolderSHA256, 32) || !checkpointHex(checkpoint.UnitSHA256, 32) ||
		!isParserCheckpointUnitKind(checkpoint.UnitKind) || checkpoint.ObservationUnixMS[0] <= 0 ||
		checkpoint.ObservationUnixMS[1] < checkpoint.ObservationUnixMS[0] {
		return checkpoint, "", errors.New("EVIDENCE_PARSER_JOURNAL_CHECKPOINT")
	}
	checksum := sha256.Sum256(data)
	return checkpoint, hex.EncodeToString(checksum[:]), nil
}

func (unit parserJournalUnit) matchesCheckpoint(checkpoint parserCheckpointObservation) bool {
	return unit.BeginOffset == checkpoint.BeginOffset && unit.NextOffset == checkpoint.NextOffset &&
		unit.Reference == checkpoint.Reference && unit.UnitKind == checkpoint.UnitKind && unit.UnitSHA256 == checkpoint.UnitSHA256
}

func observeParserJournal(config parserCheckpointConfig, directory string, old, newer parserCheckpointObservation, export func(uint64, []byte) error) (parserJournalObservation, error) {
	var report parserJournalObservation
	k := config.Kafka
	topicDigest := sha256.Sum256([]byte(k.Topic))
	topicSHA := hex.EncodeToString(topicDigest[:])
	if old.TopicSHA256 != topicSHA || newer.TopicSHA256 != topicSHA || old.TopicID != newer.TopicID ||
		(k.ExpectedTopicID != "" && old.TopicID != k.ExpectedTopicID) {
		return report, errors.New("EVIDENCE_PARSER_JOURNAL_TOPIC")
	}
	if old.NextOffset > newer.BeginOffset || newer.NextOffset-old.BeginOffset > int64(k.MaxTailRecords) {
		return report, errors.New("EVIDENCE_PARSER_JOURNAL_INTERVAL_BOUNDS")
	}
	kafkaTLS, err := config.kafkaTLS(directory)
	if err != nil {
		return report, err
	}
	ctx, cancel := context.WithTimeout(context.Background(), time.Duration(config.TimeoutMS)*time.Millisecond)
	defer cancel()
	started := time.Now().UnixMilli()
	reader, err := config.openKafka(ctx, kafkaTLS)
	if err != nil {
		return report, err
	}
	defer reader.Close()
	if reader.TopicID() != old.TopicID {
		return report, errors.New("EVIDENCE_PARSER_JOURNAL_TOPIC")
	}
	cursor := journal.Cursor{Topic: k.Topic, Partition: old.Partition, Offset: old.BeginOffset}
	version := min(newer.Version, 2)
	if export != nil {
		version = parserJournalPayloadVersion
	}
	var units []parserJournalUnit
	var previous journal.Unit
	err = reader.ObserveCommittedIntervalPayloads(ctx, cursor, newer.NextOffset, func(unit journal.Unit, position journal.UnitPosition, producer journal.UnitProducer, payload []byte, commitSHA string) error {
		if len(units) > 0 {
			if err := validateParserJournalTransition(previous, unit, version); err != nil {
				return err
			}
		}
		canonical, err := journal.EncodeUnit(unit)
		if err != nil {
			return err
		}
		checksum := sha256.Sum256(canonical)
		hash := hex.EncodeToString(checksum[:])
		if export != nil && (hash != commitSHA || !bytes.Equal(canonical, payload)) {
			return errors.New("EVIDENCE_PARSER_JOURNAL_PAYLOAD_NOT_CANONICAL")
		}
		row := parserJournalUnit{
			BeginOffset: position.BeginOffset, NextOffset: position.Cursor.Offset, Reference: unit.Snapshot.Reference,
			UnitKind: unit.Kind, UnitSHA256: hash, ProducerID: producer.ID, ProducerEpoch: producer.Epoch,
		}
		if len(units) == 0 && !row.matchesCheckpoint(old) {
			return errors.New("EVIDENCE_PARSER_JOURNAL_OLD_CHECKPOINT_CONFLICT")
		}
		if export != nil {
			row.CommitPayloadSHA256 = commitSHA
			if err := export(row.Reference.JournalSeq, payload); err != nil {
				return err
			}
		}
		units = append(units, row)
		previous = unit
		return nil
	})
	if err != nil {
		return report, err
	}
	if len(units) < 2 || !units[len(units)-1].matchesCheckpoint(newer) {
		return report, errors.New("EVIDENCE_PARSER_JOURNAL_NEW_CHECKPOINT_CONFLICT")
	}
	finished := time.Now().UnixMilli()
	if finished < started || ctx.Err() != nil {
		return report, errors.New("EVIDENCE_PARSER_JOURNAL_CLOCK_OR_DEADLINE")
	}
	return parserJournalObservation{
		Version: version, Scope: "PARSER_COMMITTED_JOURNAL_INTERVAL", TopicID: old.TopicID, TopicSHA256: topicSHA,
		Partition: old.Partition, ObservationUnixMS: [2]int64{started, finished}, Units: units,
	}, nil
}

func validateParserJournalTransition(previous, next journal.Unit, version int) error {
	if err := journal.ValidateTailTransition(previous, next); err != nil {
		return err
	}
	if version >= 2 && next.Kind == "BLOCK_COMMIT" && strings.HasPrefix(next.Snapshot.Reference.Block.ChainKey, "evm:") &&
		!next.Extends(previous.Snapshot.Reference.Block) {
		return errors.New("EVIDENCE_PARSER_JOURNAL_BLOCK_DISCONTINUITY")
	}
	return nil
}
