package main

import (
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
	Version           int                `json:"version"`
	Scope             string             `json:"scope"`
	Reference         domain.SnapshotRef `json:"reference"`
	HolderSHA256      string             `json:"holder_sha256"`
	TopicSHA256       string             `json:"topic_sha256"`
	TopicID           string             `json:"topic_id"`
	Partition         int32              `json:"partition"`
	BeginOffset       int64              `json:"begin_offset"`
	NextOffset        int64              `json:"next_offset"`
	UnitKind          string             `json:"unit_kind"`
	UnitSHA256        string             `json:"unit_sha256"`
	ObservationUnixMS [2]int64           `json:"observation_unix_ms"`
}

func runParserCheckpointObservation(args []string) error {
	flags := flag.NewFlagSet("--observe-parser-checkpoint", flag.ContinueOnError)
	flags.SetOutput(io.Discard)
	configFile := flags.String("config", "", "read-only PostgreSQL and Kafka connection configuration")
	referenceFile := flags.String("reference", "", "exact Parser SnapshotRef as JSON")
	output := flags.String("out", "", "new checkpoint observation file")
	if flags.Parse(args) != nil || flags.NArg() != 0 || *configFile == "" || *referenceFile == "" || *output == "" {
		return errors.New("EVIDENCE_PARSER_CHECKPOINT_ARGUMENTS")
	}
	var config parserCheckpointConfig
	configRaw, err := readParserCheckpointFile(*configFile, 32<<10)
	if err != nil || !decodeEvidenceJSON(configRaw, &config) {
		return errors.New("EVIDENCE_PARSER_CHECKPOINT_CONFIG")
	}
	var ref domain.SnapshotRef
	referenceRaw, err := readParserCheckpointFile(*referenceFile, 32<<10)
	if err != nil || !decodeEvidenceJSON(referenceRaw, &ref) || ref.SchemaVersion != domain.SchemaVersion || ref.Block.TimestampMS == 0 {
		return errors.New("EVIDENCE_PARSER_CHECKPOINT_REFERENCE")
	}
	if _, err := domain.RefToProto(ref); err != nil {
		return errors.New("EVIDENCE_PARSER_CHECKPOINT_REFERENCE")
	}
	report, err := observeParserCheckpoint(config, filepath.Dir(*configFile), ref)
	if err != nil {
		return err
	}
	data, err := json.Marshal(report)
	if err != nil {
		return errors.New("EVIDENCE_PARSER_CHECKPOINT_ENCODING")
	}
	return writeNew(*output, append(data, '\n'))
}

func observeParserCheckpoint(config parserCheckpointConfig, directory string, ref domain.SnapshotRef) (parserCheckpointObservation, error) {
	var report parserCheckpointObservation
	k := config.Kafka
	if config.Version != 1 || config.PostgresDSNFile == "" || config.TimeoutMS < 1 || config.TimeoutMS > 60000 ||
		len(k.Brokers) == 0 || k.Topic == "" || k.MaxPayloadBytes < 1024 || k.MaxPayloadBytes > 64<<20 ||
		k.MaxTailRecords < 3 || k.MaxTailRecords > 100000 {
		return report, errors.New("EVIDENCE_PARSER_CHECKPOINT_CONFIG")
	}
	if k.ExpectedTopicID != "" {
		decoded, err := hex.DecodeString(k.ExpectedTopicID)
		if err != nil || len(decoded) != 16 || strings.ToLower(k.ExpectedTopicID) != k.ExpectedTopicID {
			return report, errors.New("EVIDENCE_PARSER_CHECKPOINT_TOPIC_ID")
		}
	}
	resolve := func(path string) string {
		if filepath.IsAbs(path) {
			return path
		}
		return filepath.Join(directory, path)
	}
	var kafkaTLS *tls.Config
	if config.AllowPlaintext {
		if k.SecurityProtocol != "PLAINTEXT" || k.TLSCAFile != "" || k.TLSCertFile != "" || k.TLSKeyFile != "" {
			return report, errors.New("EVIDENCE_PARSER_CHECKPOINT_TLS_PROFILE")
		}
	} else {
		if k.SecurityProtocol != "SSL" || k.TLSCAFile == "" || k.TLSCertFile == "" || k.TLSKeyFile == "" {
			return report, errors.New("EVIDENCE_PARSER_CHECKPOINT_TLS_PROFILE")
		}
		var err error
		kafkaTLS, err = mtls.Load(resolve(k.TLSCAFile), resolve(k.TLSCertFile), resolve(k.TLSKeyFile))
		if err != nil {
			return report, err
		}
	}
	dsnPath := resolve(config.PostgresDSNFile)
	dsn, err := readParserCheckpointFile(dsnPath, 8192)
	if err != nil {
		return report, errors.New("EVIDENCE_PARSER_CHECKPOINT_DSN")
	}
	ctx, cancel := context.WithTimeout(context.Background(), time.Duration(config.TimeoutMS)*time.Millisecond)
	defer cancel()
	pg, err := control.OpenConfigured(ctx, strings.TrimSpace(string(dsn)), filepath.Dir(dsnPath), config.AllowPlaintext)
	if err != nil {
		return report, err
	}
	defer pg.Close()
	started := time.Now().UnixMilli()
	holder, err := pg.ObserveCommittedHolder(ctx, ref)
	if err != nil {
		return report, err
	}
	reader, err := journal.OpenReadOnly(ctx, k.Brokers, k.Topic, k.MaxPayloadBytes, k.MaxTailRecords, kafkaTLS)
	if err != nil {
		return report, err
	}
	defer reader.Close()
	if err := reader.RequireTopicID(); err != nil {
		return report, err
	}
	topicID := reader.TopicID()
	if k.ExpectedTopicID != "" && topicID != k.ExpectedTopicID {
		return report, errors.New("EVIDENCE_PARSER_CHECKPOINT_TOPIC_ID")
	}
	var position journal.UnitPosition
	var unitKind, unitHash string
	_, _, _, err = reader.ObserveTail(ctx, func(unit *journal.Unit, matched journal.UnitPosition) error {
		if unit.Snapshot.Reference.JournalSeq != ref.JournalSeq {
			return nil
		}
		if unit.Snapshot.Reference != ref || unitHash != "" {
			return errors.New("EVIDENCE_PARSER_CHECKPOINT_JOURNAL_CONFLICT")
		}
		switch unit.Kind {
		case "ONLINE_BASELINE_COMMIT", "BLOCK_COMMIT", "REORG_COMMIT":
		default:
			return errors.New("EVIDENCE_PARSER_CHECKPOINT_JOURNAL_KIND")
		}
		// The Reader verifies the original frame digest. The report identifies
		// the decoded Unit by its canonical deterministic protobuf encoding.
		hash, err := unit.CanonicalHash()
		if err != nil {
			return err
		}
		position, unitKind, unitHash = matched, unit.Kind, hash
		return nil
	})
	if err != nil {
		return report, err
	}
	if unitHash == "" {
		return report, errors.New("EVIDENCE_PARSER_CHECKPOINT_NOT_RETAINED")
	}
	afterHolder, err := pg.ObserveCommittedHolder(ctx, ref)
	if err != nil {
		return report, err
	}
	if afterHolder != holder {
		return report, errors.New("EVIDENCE_PARSER_CHECKPOINT_HOLDER_CHANGED")
	}
	finished := time.Now().UnixMilli()
	if finished < started || ctx.Err() != nil {
		return report, errors.New("EVIDENCE_PARSER_CHECKPOINT_CLOCK_OR_DEADLINE")
	}
	holderHash := sha256.Sum256([]byte(holder))
	topicHash := sha256.Sum256([]byte(k.Topic))
	return parserCheckpointObservation{
		Version: 1, Scope: "PARSER_COMMITTED_CHECKPOINT", Reference: ref,
		HolderSHA256: hex.EncodeToString(holderHash[:]), TopicSHA256: hex.EncodeToString(topicHash[:]), TopicID: topicID,
		Partition: position.Cursor.Partition, BeginOffset: position.BeginOffset, NextOffset: position.Cursor.Offset,
		UnitKind: unitKind, UnitSHA256: unitHash, ObservationUnixMS: [2]int64{started, finished},
	}, nil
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
