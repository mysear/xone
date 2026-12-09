package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"crypto/tls"
	"encoding/hex"
	"encoding/json"
	"errors"
	"flag"
	"io"
	"os"
	"path/filepath"
	"strings"
	"time"

	"xone/chain-parser-go/internal/control"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/journal"
	"xone/chain-parser-go/internal/mtls"
)

type parserCheckpointConfig struct {
	Version         int    `json:"version"`
	PostgresDSNFile string `json:"postgres_dsn_file"`
	TimeoutMS       int    `json:"timeout_ms"`
	AllowPlaintext  bool   `json:"allow_plaintext_development"`
	Kafka           struct {
		Brokers          []string `json:"brokers"`
		Topic            string   `json:"topic"`
		ExpectedTopicID  string   `json:"expected_topic_id,omitempty"`
		SecurityProtocol string   `json:"security_protocol"`
		TLSCAFile        string   `json:"tls_ca_file"`
		TLSCertFile      string   `json:"tls_cert_file"`
		TLSKeyFile       string   `json:"tls_key_file"`
		MaxPayloadBytes  int      `json:"max_payload_bytes"`
		MaxTailRecords   int      `json:"max_tail_records"`
	} `json:"kafka"`
}

type parserCheckpointObservation struct {
	Version             int                `json:"version"`
	Scope               string             `json:"scope"`
	Reference           domain.SnapshotRef `json:"reference"`
	HolderSHA256        string             `json:"holder_sha256"`
	TopicSHA256         string             `json:"topic_sha256"`
	TopicID             string             `json:"topic_id"`
	Partition           int32              `json:"partition"`
	BeginOffset         int64              `json:"begin_offset"`
	NextOffset          int64              `json:"next_offset"`
	UnitKind            string             `json:"unit_kind"`
	UnitSHA256          string             `json:"unit_sha256"`
	CommitPayloadSHA256 string             `json:"commit_payload_sha256,omitempty"`
	ObservationUnixMS   [2]int64           `json:"observation_unix_ms"`
}

const parserCheckpointPayloadVersion = 3

func runParserCheckpointObservation(args []string, forceTailTip bool) error {
	flags := flag.NewFlagSet("--observe-parser-checkpoint", flag.ContinueOnError)
	flags.SetOutput(io.Discard)
	configFile := flags.String("config", "", "read-only PostgreSQL and Kafka connection configuration")
	referenceFile := flags.String("reference", "", "exact Parser SnapshotRef as JSON")
	output := flags.String("out", "", "new checkpoint observation file")
	unitOutput := flags.String("unit-out", "", "new file for the original Kafka JournalUnit protobuf (written before the observation)")
	requireTailTip := flags.Bool("require-tail-tip", false, "require the checkpoint to be the latest Unit in the observed read_committed tail")
	if flags.Parse(args) != nil || flags.NArg() != 0 || *configFile == "" || *referenceFile == "" || *output == "" ||
		(*unitOutput != "" && filepath.Clean(*unitOutput) == filepath.Clean(*output)) {
		return errors.New("EVIDENCE_PARSER_CHECKPOINT_ARGUMENTS")
	}
	config, err := readParserCheckpointConfig(*configFile)
	if err != nil {
		return err
	}
	var ref domain.SnapshotRef
	referenceRaw, err := readParserCheckpointFile(*referenceFile, 32<<10)
	if err != nil || !decodeEvidenceJSON(referenceRaw, &ref) || ref.SchemaVersion != domain.SchemaVersion || ref.Block.TimestampMS == 0 {
		return errors.New("EVIDENCE_PARSER_CHECKPOINT_REFERENCE")
	}
	if _, err := domain.RefToProto(ref); err != nil {
		return errors.New("EVIDENCE_PARSER_CHECKPOINT_REFERENCE")
	}
	report, unit, err := observeParserCheckpoint(config, filepath.Dir(*configFile), ref, forceTailTip || *requireTailTip, *unitOutput != "")
	if err != nil {
		return err
	}
	data, err := json.Marshal(report)
	if err != nil {
		return errors.New("EVIDENCE_PARSER_CHECKPOINT_ENCODING")
	}
	if *unitOutput != "" {
		// Only the completed observation names the Unit as an accepted checkpoint.
		// If publishing the observation fails, use new paths for the retry and
		// discard the unpaired Unit once the failed attempt has been inspected.
		if err := writeNew(*unitOutput, unit); err != nil {
			return err
		}
	}
	return writeNew(*output, append(data, '\n'))
}

func readParserCheckpointConfig(path string) (parserCheckpointConfig, error) {
	var config parserCheckpointConfig
	raw, err := readParserCheckpointFile(path, 32<<10)
	if err != nil || !decodeEvidenceJSON(raw, &config) {
		return config, errors.New("EVIDENCE_PARSER_CHECKPOINT_CONFIG")
	}
	k := config.Kafka
	if config.Version != 1 || config.TimeoutMS < 1 || config.TimeoutMS > 60000 ||
		len(k.Brokers) == 0 || k.Topic == "" || k.MaxPayloadBytes < 1024 || k.MaxPayloadBytes > 64<<20 ||
		k.MaxTailRecords < 3 || k.MaxTailRecords > 100000 {
		return config, errors.New("EVIDENCE_PARSER_CHECKPOINT_CONFIG")
	}
	if k.ExpectedTopicID != "" && !checkpointHex(k.ExpectedTopicID, 16) {
		return config, errors.New("EVIDENCE_PARSER_CHECKPOINT_TOPIC_ID")
	}
	return config, nil
}

func checkpointHex(value string, byteLength int) bool {
	if len(value) != byteLength*2 || strings.ToLower(value) != value {
		return false
	}
	_, err := hex.DecodeString(value)
	return err == nil
}

func checkpointFilePath(directory, path string) string {
	if filepath.IsAbs(path) {
		return path
	}
	return filepath.Join(directory, path)
}

func (config parserCheckpointConfig) kafkaTLS(directory string) (*tls.Config, error) {
	k := config.Kafka
	if config.AllowPlaintext {
		if k.SecurityProtocol != "PLAINTEXT" || k.TLSCAFile != "" || k.TLSCertFile != "" || k.TLSKeyFile != "" {
			return nil, errors.New("EVIDENCE_PARSER_CHECKPOINT_TLS_PROFILE")
		}
		return nil, nil
	}
	if k.SecurityProtocol != "SSL" || k.TLSCAFile == "" || k.TLSCertFile == "" || k.TLSKeyFile == "" {
		return nil, errors.New("EVIDENCE_PARSER_CHECKPOINT_TLS_PROFILE")
	}
	return mtls.Load(checkpointFilePath(directory, k.TLSCAFile), checkpointFilePath(directory, k.TLSCertFile),
		checkpointFilePath(directory, k.TLSKeyFile))
}

func (config parserCheckpointConfig) openKafka(ctx context.Context, kafkaTLS *tls.Config) (*journal.Reader, error) {
	k := config.Kafka
	reader, err := journal.OpenReadOnly(ctx, k.Brokers, k.Topic, k.MaxPayloadBytes, k.MaxTailRecords, kafkaTLS)
	if err != nil {
		return nil, err
	}
	if err := reader.RequireTopicID(); err != nil {
		reader.Close()
		return nil, err
	}
	if k.ExpectedTopicID != "" && reader.TopicID() != k.ExpectedTopicID {
		reader.Close()
		return nil, errors.New("EVIDENCE_PARSER_CHECKPOINT_TOPIC_ID")
	}
	return reader, nil
}

func isParserCheckpointUnitKind(kind string) bool {
	return kind == "ONLINE_BASELINE_COMMIT" || kind == "BLOCK_COMMIT" || kind == "REORG_COMMIT"
}

func checkParserCheckpointJournal(projection control.CommittedProjection, topic, topicID string) error {
	if projection.Topic != topic || topicID != "" && projection.TopicID != topicID {
		return errors.New("EVIDENCE_PARSER_CHECKPOINT_JOURNAL_BINDING")
	}
	return nil
}

func observeParserCheckpoint(config parserCheckpointConfig, directory string, ref domain.SnapshotRef, requireTailTip, exportUnit bool) (parserCheckpointObservation, []byte, error) {
	var report parserCheckpointObservation
	if config.PostgresDSNFile == "" {
		return report, nil, errors.New("EVIDENCE_PARSER_CHECKPOINT_CONFIG")
	}
	kafkaTLS, err := config.kafkaTLS(directory)
	if err != nil {
		return report, nil, err
	}
	dsnPath := checkpointFilePath(directory, config.PostgresDSNFile)
	dsn, err := readParserCheckpointFile(dsnPath, 8192)
	if err != nil {
		return report, nil, errors.New("EVIDENCE_PARSER_CHECKPOINT_DSN")
	}
	ctx, cancel := context.WithTimeout(context.Background(), time.Duration(config.TimeoutMS)*time.Millisecond)
	defer cancel()
	pg, err := control.OpenObserverConfigured(ctx, strings.TrimSpace(string(dsn)), filepath.Dir(dsnPath), config.AllowPlaintext)
	if err != nil {
		return report, nil, err
	}
	defer pg.Close()
	started := time.Now().UnixMilli()
	projection, err := pg.ObserveCommittedJournal(ctx, ref)
	if err != nil {
		return report, nil, err
	}
	if err := checkParserCheckpointJournal(projection, config.Kafka.Topic, config.Kafka.ExpectedTopicID); err != nil {
		return report, nil, err
	}
	reader, err := config.openKafka(ctx, kafkaTLS)
	if err != nil {
		return report, nil, err
	}
	defer reader.Close()
	topicID := reader.TopicID()
	if err := checkParserCheckpointJournal(projection, config.Kafka.Topic, topicID); err != nil {
		return report, nil, err
	}
	var position journal.UnitPosition
	var unitKind, unitHash, commitHash string
	var unitBytes []byte
	observeTail := reader.ObserveTailPayloads
	if !exportUnit {
		observeTail = func(ctx context.Context, observe func(*journal.Unit, journal.UnitPosition, []byte, string) error) (*journal.Unit, journal.UnitPosition, int64, error) {
			return reader.ObserveTail(ctx, func(unit *journal.Unit, matched journal.UnitPosition) error {
				return observe(unit, matched, nil, "")
			})
		}
	}
	tip, tipPosition, _, err := observeTail(ctx, func(unit *journal.Unit, matched journal.UnitPosition, payload []byte, payloadSHA string) error {
		if unit.Snapshot.Reference.JournalSeq != ref.JournalSeq {
			return nil
		}
		if unit.Snapshot.Reference != ref || unitHash != "" {
			return errors.New("EVIDENCE_PARSER_CHECKPOINT_JOURNAL_CONFLICT")
		}
		if !isParserCheckpointUnitKind(unit.Kind) {
			return errors.New("EVIDENCE_PARSER_CHECKPOINT_JOURNAL_KIND")
		}
		// Keep the canonical receipt hash used by existing checkpoint readers.
		canonical, err := journal.EncodeUnit(*unit)
		if err != nil {
			return err
		}
		hash := sha256.Sum256(canonical)
		position, unitKind, unitHash = matched, unit.Kind, hex.EncodeToString(hash[:])
		if exportUnit {
			if err := checkParserCheckpointUnitExport(canonical, unitHash, payload, payloadSHA, config.Kafka.MaxPayloadBytes); err != nil {
				return err
			}
			unitBytes = payload
			commitHash = payloadSHA
		}
		return nil
	})
	if err != nil {
		return report, nil, err
	}
	version := 1
	if requireTailTip {
		if err := checkParserCheckpointTailTip(tip, tipPosition, ref, position, unitKind, unitHash); err != nil {
			return report, nil, err
		}
		version = 2
		if exportUnit {
			version = parserCheckpointPayloadVersion
		}
	}
	if version != parserCheckpointPayloadVersion {
		commitHash = ""
	}
	if unitHash == "" {
		return report, nil, errors.New("EVIDENCE_PARSER_CHECKPOINT_NOT_RETAINED")
	}
	after, err := pg.ObserveCommittedJournal(ctx, ref)
	if err != nil {
		return report, nil, err
	}
	if after.Holder != projection.Holder {
		return report, nil, errors.New("EVIDENCE_PARSER_CHECKPOINT_HOLDER_CHANGED")
	}
	if err := checkParserCheckpointJournal(after, config.Kafka.Topic, reader.TopicID()); err != nil {
		return report, nil, err
	}
	finished := time.Now().UnixMilli()
	if finished < started || ctx.Err() != nil {
		return report, nil, errors.New("EVIDENCE_PARSER_CHECKPOINT_CLOCK_OR_DEADLINE")
	}
	holderHash := sha256.Sum256([]byte(projection.Holder))
	topicHash := sha256.Sum256([]byte(config.Kafka.Topic))
	return parserCheckpointObservation{
		Version: version, Scope: "PARSER_COMMITTED_CHECKPOINT", Reference: ref,
		HolderSHA256: hex.EncodeToString(holderHash[:]), TopicSHA256: hex.EncodeToString(topicHash[:]), TopicID: topicID,
		Partition: position.Cursor.Partition, BeginOffset: position.BeginOffset, NextOffset: position.Cursor.Offset,
		UnitKind: unitKind, UnitSHA256: unitHash, CommitPayloadSHA256: commitHash, ObservationUnixMS: [2]int64{started, finished},
	}, unitBytes, nil
}

func checkParserCheckpointUnitExport(canonical []byte, canonicalSHA string, payload []byte, payloadSHA string, maxBytes int) error {
	if len(payload) == 0 || len(payload) > maxBytes {
		return errors.New("EVIDENCE_PARSER_CHECKPOINT_UNIT_LIMIT")
	}
	if canonicalSHA != payloadSHA || !bytes.Equal(canonical, payload) {
		return errors.New("EVIDENCE_PARSER_CHECKPOINT_UNIT_NOT_CANONICAL")
	}
	return nil
}

func checkParserCheckpointTailTip(tip *journal.Unit, tipPosition journal.UnitPosition, ref domain.SnapshotRef, position journal.UnitPosition, kind, unitSHA string) error {
	if tip == nil {
		return errors.New("EVIDENCE_PARSER_CHECKPOINT_TAIL_TIP_MISSING")
	}
	mismatch := errors.New("EVIDENCE_PARSER_CHECKPOINT_TAIL_TIP_MISMATCH")
	if unitSHA == "" || tipPosition != position || tip.Snapshot.Reference != ref || tip.Kind != kind {
		return mismatch
	}
	hash, err := tip.CanonicalHash()
	if err != nil {
		return err
	}
	if hash != unitSHA {
		return mismatch
	}
	return nil
}

func readParserCheckpointFile(path string, limit int64) ([]byte, error) {
	invalid := errors.New("EVIDENCE_PARSER_CHECKPOINT_INPUT")
	info, err := os.Stat(path)
	if err != nil || !info.Mode().IsRegular() || info.Size() == 0 || info.Size() > limit {
		return nil, invalid
	}
	f, err := os.Open(path)
	if err != nil {
		return nil, invalid
	}
	defer f.Close()
	opened, err := f.Stat()
	if err != nil || !os.SameFile(info, opened) {
		return nil, invalid
	}
	data, err := io.ReadAll(io.LimitReader(f, limit+1))
	if err != nil || len(data) == 0 || int64(len(data)) > limit {
		return nil, invalid
	}
	return data, nil
}
