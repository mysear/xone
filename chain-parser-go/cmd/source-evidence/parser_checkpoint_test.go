package main

import (
	"crypto/sha256"
	"encoding/hex"
	"strings"
	"testing"

	"xone/chain-parser-go/internal/control"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/journal"
)

func TestParserCheckpointUnitExportRequiresOriginalCanonicalPayload(t *testing.T) {
	canonical := []byte{0x0a, 0x01, 'x'}
	hash := sha256.Sum256(canonical)
	unitHash := hex.EncodeToString(hash[:])
	// Field 100 is valid protobuf wire data but absent from the expected schema.
	nonCanonical := append(append([]byte(nil), canonical...), 0xa0, 0x06, 0x01)
	otherHash := sha256.Sum256(nonCanonical)
	if err := checkParserCheckpointUnitExport(canonical, unitHash, canonical, unitHash, 1024); err != nil {
		t.Fatalf("original canonical payload was rejected: %v", err)
	}
	if err := checkParserCheckpointUnitExport(canonical, unitHash, nonCanonical, hex.EncodeToString(otherHash[:]), 1024); err == nil || err.Error() != "EVIDENCE_PARSER_CHECKPOINT_UNIT_NOT_CANONICAL" {
		t.Fatalf("a different original payload was accepted: %v", err)
	}
}

func TestParserCheckpointRequiresObservedJournalBinding(t *testing.T) {
	const topic = "canonical.evm.1"
	topicID := strings.Repeat("a", 32)
	projection := control.CommittedProjection{Topic: topic, TopicID: topicID}
	for _, tc := range []struct {
		name, topic, topicID string
		ok                   bool
	}{
		{"bound broker topic", topic, topicID, true},
		{"configuration omits UUID before broker lookup", topic, "", true},
		{"same name with recreated UUID", topic, strings.Repeat("b", 32), false},
		{"different topic", "other.evm.1", topicID, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			err := checkParserCheckpointJournal(projection, tc.topic, tc.topicID)
			if tc.ok && err != nil || !tc.ok && (err == nil || err.Error() != "EVIDENCE_PARSER_CHECKPOINT_JOURNAL_BINDING") {
				t.Fatalf("journal binding result: %v", err)
			}
		})
	}
}

func TestParserCheckpointRequiresExactReadCommittedTailTip(t *testing.T) {
	checksum := strings.Repeat("1", 64)
	ref := domain.SnapshotRef{
		Block: domain.BlockRef{ChainKey: "evm:1", Number: 20, Hash: "0x" + checksum,
			ParentHash: "0x" + strings.Repeat("2", 64), TimestampMS: 1000},
		CanonicalEpoch: 1, JournalSeq: 2, SchemaVersion: 1, AdapterSetHash: checksum, OnlineGeneration: 1,
		ScopeHash: checksum, WriterEpoch: 1, OwnerService: "chain-parser-go", OwnerAssignmentVersion: 1,
	}
	unit := journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: domain.Snapshot{Reference: ref, Source: "observed"}}
	unitSHA, err := unit.CanonicalHash()
	if err != nil {
		t.Fatal(err)
	}
	position := journal.UnitPosition{BeginOffset: 20, Cursor: journal.Cursor{Topic: "candidate", Offset: 23}}
	if err := checkParserCheckpointTailTip(&unit, position, ref, position, unit.Kind, unitSHA); err != nil {
		t.Fatalf("exact tip was rejected: %v", err)
	}
	moved := position
	moved.BeginOffset++
	changed := unit
	changed.Snapshot.Source = "different payload at the same reference"
	newer := unit
	newer.Snapshot.Reference.JournalSeq++
	for _, tc := range []struct {
		name string
		tip  *journal.Unit
		pos  journal.UnitPosition
		want string
	}{
		{"missing tip", nil, position, "EVIDENCE_PARSER_CHECKPOINT_TAIL_TIP_MISSING"},
		{"later unit", &newer, position, "EVIDENCE_PARSER_CHECKPOINT_TAIL_TIP_MISMATCH"},
		{"different position", &unit, moved, "EVIDENCE_PARSER_CHECKPOINT_TAIL_TIP_MISMATCH"},
		{"different payload", &changed, position, "EVIDENCE_PARSER_CHECKPOINT_TAIL_TIP_MISMATCH"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			err := checkParserCheckpointTailTip(tc.tip, tc.pos, ref, position, unit.Kind, unitSHA)
			if err == nil || err.Error() != tc.want {
				t.Fatalf("got %v, want %s", err, tc.want)
			}
		})
	}
}
