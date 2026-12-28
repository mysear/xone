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

func solanaRetainedPairRefs() (domain.SnapshotRef, domain.SnapshotRef) {
	base58 := strings.Repeat("1", 31)
	ref := domain.SnapshotRef{
		Block:          domain.BlockRef{ChainKey: "solana:localnet", Number: 40, Hash: base58 + "2", ParentHash: base58 + "3", TimestampMS: 2000},
		CanonicalEpoch: 1, JournalSeq: 8, SchemaVersion: domain.SchemaVersion, AdapterSetHash: strings.Repeat("1", 64),
		OnlineGeneration: 3, ScopeHash: strings.Repeat("2", 64), WriterEpoch: 4, OwnerService: "chain-parser-rust", OwnerAssignmentVersion: 1,
	}
	next := ref
	next.Block.Number += 2 // A skipped Solana slot can still leave a direct parent.
	next.Block.TimestampMS += 1000
	next.Block.Hash, next.Block.ParentHash = base58+"4", ref.Block.Hash
	next.JournalSeq += 2
	next.OnlineGeneration++
	next.WriterEpoch++
	next.ScopeHash = strings.Repeat("3", 64)
	return ref, next
}

func retainedSolanaTestUnit(kind string, ref domain.SnapshotRef) journal.Unit {
	return journal.Unit{Kind: kind, Snapshot: domain.Snapshot{Reference: ref, Source: "retained-test"}}
}

func TestSolanaRetainedPairReferencesAndDirectBankContinuity(t *testing.T) {
	old, next := solanaRetainedPairRefs()
	input, _ := json.Marshal([]domain.SnapshotRef{old, next})
	if refs, err := parseSolanaPairReferences(input); err != nil || refs != [2]domain.SnapshotRef{old, next} {
		t.Fatalf("valid references got %+v, %v", refs, err)
	}
	for _, refs := range [][]domain.SnapshotRef{{next, old}, {old, next, next}} {
		raw, _ := json.Marshal(refs)
		if _, err := parseSolanaPairReferences(raw); err == nil {
			t.Fatalf("invalid reference list accepted: %+v", refs)
		}
	}
	barrier := old
	barrier.JournalSeq++
	after := retainedSolanaTestUnit("ONLINE_BASELINE_COMMIT", next)
	begin := retainedSolanaTestUnit("ONLINE_BASELINE_COMMIT", old)
	revoked := retainedSolanaTestUnit("ONLINE_SCOPE_REVOKED", barrier)
	if err := validateSolanaPairTransition(begin, revoked); err != nil {
		t.Fatalf("exact revocation rejected: %v", err)
	}
	if err := validateSolanaPairTransition(revoked, after); err != nil {
		t.Fatalf("new scope and direct finalized Bank rejected: %v", err)
	}
	direct := after
	direct.Kind = "BLOCK_COMMIT"
	direct.Snapshot.Reference.JournalSeq = old.JournalSeq + 1
	direct.Snapshot.Reference.OnlineGeneration = old.OnlineGeneration
	direct.Snapshot.Reference.WriterEpoch = old.WriterEpoch
	direct.Snapshot.Reference.ScopeHash = old.ScopeHash
	if err := validateSolanaPairTransition(begin, direct); err != nil {
		t.Fatalf("same-generation BLOCK_COMMIT rejected: %v", err)
	}
	if err := validateSolanaPairTransition(begin, after); err == nil {
		t.Fatal("baseline bypassed a missing journal sequence")
	}
	bad := after
	bad.Snapshot.Reference.Block.ParentHash = old.Block.ParentHash
	if err := validateSolanaPairTransition(revoked, bad); err == nil {
		t.Fatal("new baseline bypassed unrelated ancestry")
	}
	bad = revoked
	bad.Kind = "REORG_BEGIN"
	bad.Snapshot.Reference.CanonicalEpoch++
	if err := validateSolanaPairTransition(begin, bad); err == nil {
		t.Fatal("fork transition passed as a retained finalized Bank interval")
	}
}

func TestSolanaRetainedPairRefusesProducerReuseAndEquivocalUnit(t *testing.T) {
	producers := solanaPairProducers{epochs: make(map[int64]int16)}
	for _, sample := range []struct {
		writer   uint64
		producer journal.UnitProducer
		pass     bool
	}{
		{4, journal.UnitProducer{ID: 12, Epoch: 1}, true},
		{4, journal.UnitProducer{ID: 13, Epoch: 1}, false},
		{5, journal.UnitProducer{ID: 12, Epoch: 1}, false},
		{5, journal.UnitProducer{ID: 12, Epoch: 2}, true},
		{6, journal.UnitProducer{ID: 13, Epoch: 1}, true},
		{7, journal.UnitProducer{ID: 12, Epoch: 2}, false},
	} {
		if err := producers.observe(sample.writer, sample.producer); (err == nil) != sample.pass {
			t.Fatalf("producer %+v at writer %d gave %v", sample.producer, sample.writer, err)
		}
	}
	old, _ := solanaRetainedPairRefs()
	unit := retainedSolanaTestUnit("ONLINE_BASELINE_COMMIT", old)
	raw, err := journal.EncodeUnit(unit)
	if err != nil {
		t.Fatal(err)
	}
	sum := sha256.Sum256(raw)
	digest := hex.EncodeToString(sum[:])
	pos := journal.UnitPosition{BeginOffset: 5, Cursor: journal.Cursor{Topic: "solana-test", Offset: 8}}
	producer := journal.UnitProducer{ID: 12, Epoch: 2}
	anchor := solanaPairAnchor{position: pos, kind: unit.Kind, digest: digest}
	row, err := matchSolanaPairAnchor(unit, pos, producer, old, anchor, raw, digest, 16<<10)
	if err != nil || row.UnitSHA256 != digest || row.CommitPayloadSHA256 != digest ||
		row.ProducerID != producer.ID || row.ProducerEpoch != producer.Epoch {
		t.Fatalf("matched row %+v, %v", row, err)
	}
	unit.Snapshot.Source = "equivocal payload at same full reference"
	other, err := journal.EncodeUnit(unit)
	if err != nil {
		t.Fatal(err)
	}
	otherSum := sha256.Sum256(other)
	if _, err = matchSolanaPairAnchor(unit, pos, producer, old, anchor, other, hex.EncodeToString(otherSum[:]), 16<<10); err == nil || err.Error() != "EVIDENCE_SOLANA_RETAINED_PAIR_DIGEST" {
		t.Fatalf("different Unit at same physical location: %v", err)
	}
}

func TestSolanaJournalPayloadUsesActualCommitPinAndEncoding(t *testing.T) {
	fixture, err := os.ReadFile("../../test/contracts/orca-state.json")
	if err != nil {
		t.Fatal(err)
	}
	var pool domain.Pool
	if err := json.Unmarshal(fixture, &pool); err != nil || pool.OrcaWhirlpool == nil {
		t.Fatalf("expected an Orca Whirlpool fixture: %v", err)
	}
	pools := []domain.Pool{pool}
	ref, _ := solanaRetainedPairRefs()
	ref.Block.Number = pool.OrcaWhirlpool.BankSlot
	ref.ScopeHash, err = domain.ScopeHash(pools)
	if err != nil {
		t.Fatal(err)
	}
	unit := retainedSolanaTestUnit("ONLINE_BASELINE_COMMIT", ref)
	unit.Snapshot.Pools = pools
	raw, err := journal.EncodeUnit(unit)
	if err != nil {
		t.Fatal(err)
	}
	sum := sha256.Sum256(raw)
	pin := hex.EncodeToString(sum[:])
	if err := verifySolanaJournalPayload(unit, raw, pin, 16<<10); err != nil {
		t.Fatal(err)
	}
	if err := verifySolanaJournalPayload(unit, raw, pin, len(raw)-1); err == nil || err.Error() != "EVIDENCE_PARSER_CHECKPOINT_UNIT_LIMIT" {
		t.Fatalf("oversized payload: %v", err)
	}
	noncanonical := protowire.AppendTag(append([]byte(nil), raw...), 99, protowire.VarintType)
	noncanonical = protowire.AppendVarint(noncanonical, 1)
	decoded, err := journal.DecodeUnit(noncanonical)
	if err != nil {
		t.Fatalf("fixture must still decode the same unit: %v", err)
	}
	if err := verifySolanaJournalPayload(decoded, noncanonical, pin, 16<<10); err == nil || err.Error() != "EVIDENCE_SOLANA_JOURNAL_PAYLOAD_CHECKSUM" {
		t.Fatalf("mismatching physical digest: %v", err)
	}
	sum = sha256.Sum256(noncanonical)
	if err := verifySolanaJournalPayload(decoded, noncanonical, hex.EncodeToString(sum[:]), 16<<10); err == nil || err.Error() != "EVIDENCE_SOLANA_JOURNAL_PAYLOAD_NOT_CANONICAL" {
		t.Fatalf("noncanonical payload with a valid COMMIT digest: %v", err)
	}
}

func TestSolanaRetainedPairOutputCannotOverwrite(t *testing.T) {
	out := filepath.Join(t.TempDir(), "retained")
	if err := writeSolanaRetainedPair(out, [2][]byte{[]byte("a"), []byte("b")}, []byte("receipt")); err != nil {
		t.Fatal(err)
	}
	if err := writeSolanaRetainedPair(out, [2][]byte{[]byte("other"), []byte("other")}, []byte("other")); err == nil {
		t.Fatal("second write accepted")
	}
	receipt, err := os.ReadFile(filepath.Join(out, "receipt.json"))
	if err != nil || string(receipt) != "receipt" {
		t.Fatalf("original receipt changed: %q %v", receipt, err)
	}
}
