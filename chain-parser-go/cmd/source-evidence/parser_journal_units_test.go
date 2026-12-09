package main

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"google.golang.org/protobuf/encoding/protowire"

	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/journal"
)

func journalEvidenceFixture(t *testing.T) (parserJournalObservation, [2][]byte) {
	t.Helper()
	input, err := os.ReadFile("../../test/fixtures/evm/baseline.json")
	if err != nil {
		t.Fatal(err)
	}
	var snapshot domain.Snapshot
	if err := json.Unmarshal(input, &snapshot); err != nil {
		t.Fatal(err)
	}
	snapshot.Reference.Block.ChainKey = "evm:43114"
	for index := range snapshot.Pools {
		snapshot.Pools[index].ChainKey = "evm:43114"
	}
	snapshot.Reference.ScopeHash, err = domain.ScopeHash(snapshot.Pools)
	if err != nil {
		t.Fatal(err)
	}
	base := journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: snapshot}
	first := snapshot.Reference.Block
	first.Number++
	first.ParentHash, first.Hash = first.Hash, "0x"+strings.Repeat("d", 64)
	tip := first
	tip.Number++
	tip.ParentHash, tip.Hash = first.Hash, "0x"+strings.Repeat("e", 64)
	snapshot.Reference.Block = tip
	snapshot.Reference.JournalSeq++
	settled := journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: snapshot, NormalizedFacts: &domain.FactBatch{
		SchemaVersion: 1, DecoderVersion: domain.AvalancheSettlementDecoder,
		Blocks: []domain.FactBlock{{Block: first}, {Block: tip}},
	}}
	report := parserJournalObservation{Version: parserJournalPayloadVersion, Scope: "PARSER_COMMITTED_JOURNAL_INTERVAL",
		TopicID: strings.Repeat("1", 32), TopicSHA256: strings.Repeat("2", 64),
		OldCheckpointSHA256: strings.Repeat("3", 64), NewCheckpointSHA256: strings.Repeat("4", 64),
		ObservationUnixMS: [2]int64{10, 11},
	}
	var payloads [2][]byte
	for index, unit := range []journal.Unit{base, settled} {
		payloads[index], err = journal.EncodeUnit(unit)
		if err != nil {
			t.Fatal(err)
		}
		begin := int64(4 + index*5) // Offsets can contain Kafka control records between Units.
		pin := journalEvidenceDigest(payloads[index])
		report.Units = append(report.Units, parserJournalUnit{
			BeginOffset: begin, NextOffset: begin + 3, Reference: unit.Snapshot.Reference, UnitKind: unit.Kind,
			UnitSHA256: pin, CommitPayloadSHA256: pin, ProducerID: 4, ProducerEpoch: 1,
		})
	}
	return report, payloads
}

func journalEvidenceDigest(raw []byte) string {
	sum := sha256.Sum256(raw)
	return hex.EncodeToString(sum[:])
}

func writeJournalEvidenceFixture(t *testing.T, report parserJournalObservation, payloads [2][]byte) (string, string, string) {
	t.Helper()
	directory := t.TempDir()
	unitsDir := filepath.Join(directory, "units")
	export, err := newParserJournalUnitExport(unitsDir)
	if err != nil {
		t.Fatal(err)
	}
	for index, raw := range payloads {
		if err := export.write(report.Units[index].Reference.JournalSeq, raw); err != nil {
			t.Fatal(err)
		}
	}
	encoded, err := json.Marshal(report)
	if err != nil {
		t.Fatal(err)
	}
	encoded = append(encoded, '\n')
	interval := filepath.Join(directory, "interval.json")
	if err := writeNew(interval, encoded); err != nil {
		t.Fatal(err)
	}
	return interval, journalEvidenceDigest(encoded), unitsDir
}

func TestVerifyParserJournalUnitExactCoverageAndPins(t *testing.T) {
	report, payloads := journalEvidenceFixture(t)
	interval, pin, unitsDir := writeJournalEvidenceFixture(t, report, payloads)
	proof, err := verifyParserJournalUnits(interval, pin, unitsDir)
	if err != nil || proof.Version != 2 || proof.Verdict != "PASS" || proof.UnitCount != 2 || proof.IntervalSHA256 != pin ||
		proof.BeginOffset != 4 || proof.NextOffset != 12 || proof.TopicID != report.TopicID {
		t.Fatalf("proof %+v, error %v", proof, err)
	}
	if _, err := verifyParserJournalUnits(interval, strings.Repeat("0", 64), unitsDir); err == nil || err.Error() != "EVIDENCE_PARSER_JOURNAL_INTERVAL_PIN" {
		t.Fatalf("wrong interval pin: %v", err)
	}
	extra := filepath.Join(unitsDir, "unit-3.pb")
	if err := writeNew(extra, payloads[0]); err != nil {
		t.Fatal(err)
	}
	if _, err := verifyParserJournalUnits(interval, pin, unitsDir); err == nil || err.Error() != "EVIDENCE_PARSER_JOURNAL_UNIT_COVERAGE" {
		t.Fatalf("extra unit: %v", err)
	}
	if err := os.Remove(extra); err != nil {
		t.Fatal(err)
	}
	first := filepath.Join(unitsDir, parserJournalUnitName(report.Units[0].Reference.JournalSeq))
	if err := os.WriteFile(first, payloads[1], 0600); err != nil {
		t.Fatal(err)
	}
	if _, err := verifyParserJournalUnits(interval, pin, unitsDir); err == nil || err.Error() != "EVIDENCE_PARSER_JOURNAL_UNIT_PIN" {
		t.Fatalf("swapped unit bytes: %v", err)
	}
}

func TestVerifyParserJournalUnitRejectsNoncanonicalProtobufDespitePins(t *testing.T) {
	report, payloads := journalEvidenceFixture(t)
	payloads[1] = protowire.AppendTag(payloads[1], 99, protowire.VarintType)
	payloads[1] = protowire.AppendVarint(payloads[1], 1)
	report.Units[1].UnitSHA256 = journalEvidenceDigest(payloads[1])
	report.Units[1].CommitPayloadSHA256 = report.Units[1].UnitSHA256
	interval, pin, unitsDir := writeJournalEvidenceFixture(t, report, payloads)
	if _, err := verifyParserJournalUnits(interval, pin, unitsDir); err == nil || err.Error() != "EVIDENCE_PARSER_JOURNAL_PAYLOAD_NOT_CANONICAL" {
		t.Fatalf("noncanonical unit: %v", err)
	}
}

func TestVerifyParserJournalUnitChecksAvalancheBatchFirstParent(t *testing.T) {
	report, payloads := journalEvidenceFixture(t)
	unit, err := journal.DecodeUnit(payloads[1])
	if err != nil {
		t.Fatal(err)
	}
	unit.NormalizedFacts.Blocks[0].Block.ParentHash = "0x" + strings.Repeat("f", 64)
	payloads[1], err = journal.EncodeUnit(unit)
	if err != nil {
		t.Fatal(err)
	}
	report.Units[1].UnitSHA256 = journalEvidenceDigest(payloads[1])
	report.Units[1].CommitPayloadSHA256 = report.Units[1].UnitSHA256
	interval, pin, unitsDir := writeJournalEvidenceFixture(t, report, payloads)
	if _, err := verifyParserJournalUnits(interval, pin, unitsDir); err == nil || err.Error() != "EVIDENCE_PARSER_JOURNAL_BLOCK_DISCONTINUITY" {
		t.Fatalf("unrelated first normalized block: %v", err)
	}
}

func TestVerifyParserJournalUnitsRequiresOriginalCommitPayloadPins(t *testing.T) {
	report, payloads := journalEvidenceFixture(t)
	report.Units[1].CommitPayloadSHA256 = strings.Repeat("b", 64)
	interval, pin, unitsDir := writeJournalEvidenceFixture(t, report, payloads)
	if _, err := verifyParserJournalUnits(interval, pin, unitsDir); err == nil || err.Error() != "EVIDENCE_PARSER_JOURNAL_COMMIT_PAYLOAD_PIN" {
		t.Fatalf("different COMMIT pin: %v", err)
	}
	report.Version = 2
	for index := range report.Units {
		report.Units[index].CommitPayloadSHA256 = ""
	}
	interval, pin, unitsDir = writeJournalEvidenceFixture(t, report, payloads)
	if _, err := verifyParserJournalUnits(interval, pin, unitsDir); err == nil || err.Error() != "EVIDENCE_PARSER_JOURNAL_INTERVAL_SHAPE" {
		t.Fatalf("summary-only interval with matching reconstructed files: %v", err)
	}
}

func TestParserJournalUnitExportRollsBackStagedFilesAndChecksBudget(t *testing.T) {
	parent := t.TempDir()
	directory := filepath.Join(parent, "units")
	export, err := newParserJournalUnitExport(directory)
	if err != nil {
		t.Fatal(err)
	}
	if err := export.write(1, []byte{1}); err != nil {
		t.Fatal(err)
	}
	if _, err := newParserJournalUnitExport(directory); err == nil {
		t.Fatal("existing directory was reopened for output")
	}
	export.bytes = maxParserJournalBundleBytes
	if err := export.write(2, []byte{2}); err == nil {
		t.Fatal("aggregate output limit was ignored")
	}
	export.rollback()
	if _, err := os.Stat(directory); !os.IsNotExist(err) {
		t.Fatalf("partial unit directory remains: %v", err)
	}
}
