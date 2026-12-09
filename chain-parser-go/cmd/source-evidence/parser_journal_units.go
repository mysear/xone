package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"flag"
	"io"
	"os"
	"path/filepath"
	"strconv"
	"strings"

	"xone/chain-parser-go/internal/journal"
)

const (
	maxParserJournalIntervalBytes = 64 << 20
	maxParserJournalUnitBytes     = 64 << 20
	maxParserJournalBundleBytes   = 512 << 20
	maxParserJournalOffsets       = 100000
)

type parserJournalUnitExport struct {
	directory string
	created   []string
	bytes     int
}

func parserJournalUnitName(sequence uint64) string {
	return "unit-" + strconv.FormatUint(sequence, 10) + ".pb"
}

func newParserJournalUnitExport(directory string) (*parserJournalUnitExport, error) {
	directory = filepath.Clean(directory)
	if err := os.Mkdir(directory, 0700); err != nil {
		return nil, errors.New("EVIDENCE_OUTPUT_EXISTS_OR_UNAVAILABLE")
	}
	return &parserJournalUnitExport{directory: directory}, nil
}

func (export *parserJournalUnitExport) write(sequence uint64, raw []byte) error {
	if sequence == 0 || len(raw) == 0 || len(raw) > maxParserJournalUnitBytes || len(raw) > maxParserJournalBundleBytes-export.bytes {
		return errors.New("EVIDENCE_PARSER_JOURNAL_UNIT_EXPORT_LIMIT")
	}
	path := filepath.Join(export.directory, parserJournalUnitName(sequence))
	if err := writeNew(path, raw); err != nil {
		return err
	}
	export.created = append(export.created, path)
	export.bytes += len(raw)
	return nil
}

func (export *parserJournalUnitExport) syncParent() error {
	parent, err := os.Open(filepath.Dir(export.directory))
	if err != nil {
		return errors.New("EVIDENCE_DIRECTORY")
	}
	defer parent.Close()
	if parent.Sync() != nil {
		return errors.New("EVIDENCE_DIRECTORY")
	}
	return nil
}

func (export *parserJournalUnitExport) rollback() {
	for _, path := range export.created {
		_ = os.Remove(path)
	}
	_ = os.Remove(export.directory)
}

type parserJournalUnitVerification struct {
	Version        int    `json:"version"`
	Scope          string `json:"scope"`
	Verdict        string `json:"verdict"`
	IntervalSHA256 string `json:"interval_sha256"`
	UnitCount      int    `json:"unit_count"`
	TopicID        string `json:"topic_id"`
	BeginOffset    int64  `json:"begin_offset"`
	NextOffset     int64  `json:"next_offset"`
}

func runParserJournalUnitVerification(args []string) error {
	flags := flag.NewFlagSet("--verify-parser-journal-units", flag.ContinueOnError)
	flags.SetOutput(io.Discard)
	interval := flags.String("interval", "", "original committed journal interval observation")
	pin := flags.String("expected-interval-sha256", "", "independently pinned interval SHA-256")
	unitsDir := flags.String("units-dir", "", "directory containing exactly the exported Unit files")
	if flags.Parse(args) != nil || flags.NArg() != 0 || *interval == "" || *unitsDir == "" || !checkpointHex(*pin, 32) {
		return errors.New("EVIDENCE_PARSER_JOURNAL_UNITS_ARGUMENTS")
	}
	report, err := verifyParserJournalUnits(*interval, *pin, *unitsDir)
	if err != nil {
		return err
	}
	return json.NewEncoder(os.Stdout).Encode(report)
}

func readParserJournalInterval(path, pin string) (parserJournalObservation, error) {
	var report parserJournalObservation
	raw, err := readParliaOwnerInput(path, maxParserJournalIntervalBytes)
	if err != nil || !sourceEvidenceDigestMatches(raw, pin) {
		return report, errors.New("EVIDENCE_PARSER_JOURNAL_INTERVAL_PIN")
	}
	if !decodeEvidenceJSON(raw, &report) || report.Version != parserJournalPayloadVersion ||
		report.Scope != "PARSER_COMMITTED_JOURNAL_INTERVAL" || report.Partition != 0 ||
		!checkpointHex(report.TopicID, 16) || report.TopicID == strings.Repeat("0", 32) ||
		!checkpointHex(report.TopicSHA256, 32) || !checkpointHex(report.OldCheckpointSHA256, 32) ||
		!checkpointHex(report.NewCheckpointSHA256, 32) || report.ObservationUnixMS[0] <= 0 ||
		report.ObservationUnixMS[1] < report.ObservationUnixMS[0] ||
		len(report.Units) < 2 || len(report.Units) > maxParserJournalOffsets/3 {
		return report, errors.New("EVIDENCE_PARSER_JOURNAL_INTERVAL_SHAPE")
	}
	// Reproduce the original collector's projection to reject ambiguous keys,
	// missing zero-valued fields and alternative representations of the pin.
	canonical, err := json.Marshal(report)
	var compact bytes.Buffer
	if err != nil || json.Compact(&compact, raw) != nil || !bytes.Equal(canonical, compact.Bytes()) {
		return report, errors.New("EVIDENCE_PARSER_JOURNAL_INTERVAL_SHAPE")
	}
	return report, nil
}

func verifyParserJournalUnits(interval, pin, unitsDir string) (parserJournalUnitVerification, error) {
	var proof parserJournalUnitVerification
	report, err := readParserJournalInterval(interval, pin)
	if err != nil {
		return proof, err
	}
	unitsDir = filepath.Clean(unitsDir)
	info, err := os.Lstat(unitsDir)
	if err != nil || !info.IsDir() {
		return proof, errors.New("EVIDENCE_PARSER_JOURNAL_UNITS_DIRECTORY")
	}
	dir, err := os.Open(unitsDir)
	if err != nil {
		return proof, errors.New("EVIDENCE_PARSER_JOURNAL_UNITS_DIRECTORY")
	}
	defer dir.Close()
	opened, err := dir.Stat()
	if err != nil || !os.SameFile(info, opened) {
		return proof, errors.New("EVIDENCE_PARSER_JOURNAL_UNITS_DIRECTORY")
	}
	entries, err := dir.ReadDir(len(report.Units) + 1)
	if (err != nil && err != io.EOF) || len(entries) != len(report.Units) {
		return proof, errors.New("EVIDENCE_PARSER_JOURNAL_UNIT_COVERAGE")
	}
	firstOffset := report.Units[0].BeginOffset
	if firstOffset < 0 || !isParserCheckpointUnitKind(report.Units[0].UnitKind) ||
		!isParserCheckpointUnitKind(report.Units[len(report.Units)-1].UnitKind) {
		return proof, errors.New("EVIDENCE_PARSER_JOURNAL_INTERVAL_BOUNDS")
	}
	remaining := maxParserJournalBundleBytes
	var previous journal.Unit
	var previousNext int64
	for index, row := range report.Units {
		sequence := row.Reference.JournalSeq
		if row.BeginOffset < previousNext || row.NextOffset <= row.BeginOffset || row.NextOffset-row.BeginOffset < 3 ||
			row.NextOffset-firstOffset > maxParserJournalOffsets || row.ProducerID < 0 || row.ProducerEpoch < 0 ||
			sequence <= previous.Snapshot.Reference.JournalSeq || !checkpointHex(row.UnitSHA256, 32) {
			return proof, errors.New("EVIDENCE_PARSER_JOURNAL_UNIT_POSITION")
		}
		if row.CommitPayloadSHA256 != row.UnitSHA256 {
			return proof, errors.New("EVIDENCE_PARSER_JOURNAL_COMMIT_PAYLOAD_PIN")
		}
		raw, err := readParliaOwnerInput(filepath.Join(unitsDir, parserJournalUnitName(sequence)), min(remaining, maxParserJournalUnitBytes))
		if err != nil {
			return proof, errors.New("EVIDENCE_PARSER_JOURNAL_UNIT_INPUT_OR_LIMIT")
		}
		remaining -= len(raw)
		if !sourceEvidenceDigestMatches(raw, row.CommitPayloadSHA256) {
			return proof, errors.New("EVIDENCE_PARSER_JOURNAL_UNIT_PIN")
		}
		unit, err := journal.DecodeUnit(raw)
		if err != nil || unit.Kind != row.UnitKind || unit.Snapshot.Reference != row.Reference ||
			(!isParserCheckpointUnitKind(unit.Kind) && unit.Kind != "REORG_BEGIN" && unit.Kind != "ONLINE_SCOPE_REVOKED") ||
			unit.Snapshot.Validate(row.Reference.OwnerService, row.Reference.OwnerAssignmentVersion) != nil {
			return proof, errors.New("EVIDENCE_PARSER_JOURNAL_UNIT_IDENTITY")
		}
		canonical, err := journal.EncodeUnit(unit)
		if err != nil || !bytes.Equal(canonical, raw) {
			return proof, errors.New("EVIDENCE_PARSER_JOURNAL_PAYLOAD_NOT_CANONICAL")
		}
		if index > 0 {
			if err := validateParserJournalTransition(previous, unit, report.Version); err != nil {
				return proof, err
			}
		}
		previous, previousNext = unit, row.NextOffset
	}
	return parserJournalUnitVerification{
		Version: 2, Scope: "PARSER_COMMITTED_JOURNAL_UNITS_VERIFIED", Verdict: "PASS", IntervalSHA256: pin,
		UnitCount: len(report.Units), TopicID: report.TopicID, BeginOffset: firstOffset, NextOffset: previousNext,
	}, nil
}
