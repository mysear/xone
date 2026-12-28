package main

import (
	"encoding/json"
	"strings"
	"testing"

	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/journal"
)

func TestSolanaSourceTipCommitKindsIncludeSameGenerationBlockCommit(t *testing.T) {
	for _, kind := range []string{"ONLINE_BASELINE_COMMIT", "BLOCK_COMMIT"} {
		if !isSolanaSourceTipCommitKind(kind) {
			t.Fatalf("%s was not selectable as a Solana source tip", kind)
		}
	}
	if isSolanaSourceTipCommitKind("REORG_COMMIT") {
		t.Fatal("reorg commit was selectable as a Solana source tip")
	}
}

func TestSolanaSourceTipSelectionChoosesBlockCommitTip(t *testing.T) {
	old, next := solanaRetainedPairRefs()
	units := []journal.Unit{
		{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: domain.Snapshot{Reference: old}},
		{Kind: "BLOCK_COMMIT", Snapshot: domain.Snapshot{Reference: next}},
	}
	if got := selectSolanaSourceTipCommitKind(units); got != "BLOCK_COMMIT" {
		t.Fatalf("selected tip kind %q", got)
	}
}

func TestSolanaSourceTipsRequireMeasuredFirstBackupAndConsecutiveFollow(t *testing.T) {
	old, next := solanaRetainedPairRefs()
	next.ScopeHash = old.ScopeHash
	last := next
	last.JournalSeq++
	last.OnlineGeneration++
	last.Block.Number++
	last.Block.Hash, last.Block.ParentHash = strings.Repeat("1", 31)+"5", next.Block.Hash
	stamp := func(ref domain.SnapshotRef, begin int64, source, session string) *solanaSourceTip {
		return &solanaSourceTip{
			observation: parserCheckpointObservation{
				Reference: ref, HolderSHA256: "holder", TopicID: "topic", TopicSHA256: "topic-digest",
				BeginOffset: begin, NextOffset: begin + 3, ObservationUnixMS: [2]int64{begin, begin + 2},
			},
			source: solanaTipSource{id: source, session: session, catalog: "catalog"},
		}
	}
	position := func(tip *solanaSourceTip) solanaTipPosition {
		return solanaTipPosition{tip.observation.Reference, tip.observation.BeginOffset, tip.observation.NextOffset}
	}
	primary, first, continued := stamp(old, 10, "primary", "primary-session"),
		stamp(next, 17, "backup", "backup-session"), stamp(last, 21, "backup", "backup-session")
	parent := old
	parent.JournalSeq--
	parent.OnlineGeneration--
	parent.Block.Number--
	parent.Block.TimestampMS--
	parent.Block.Hash, parent.Block.ParentHash = old.Block.ParentHash, strings.Repeat("1", 31)+"6"
	primary.previous = solanaTipPosition{parent, 6, 9}
	primary.previousSource = primary.source
	first.previous, continued.previous = position(primary), position(first)

	var tips [3]*solanaSourceTip
	if complete, err := acceptSolanaSourceTip(&tips, primary, "primary", "backup"); err != nil || complete || tips[0] != primary {
		t.Fatalf("paired primary rejected: %v %v", complete, err)
	}
	for field, mutate := range map[string]func(*solanaSourceTip){
		"missing predecessor": func(tip *solanaSourceTip) { tip.previous = solanaTipPosition{} },
		"unknown source":      func(tip *solanaSourceTip) { tip.previousSource = solanaTipSource{} },
		"different source":    func(tip *solanaSourceTip) { tip.previousSource.id = "backup" },
		"journal gap":         func(tip *solanaSourceTip) { tip.previous.reference.JournalSeq-- },
		"scope rollover":      func(tip *solanaSourceTip) { tip.previous.reference.ScopeHash = next.AdapterSetHash },
		"writer rollover":     func(tip *solanaSourceTip) { tip.previous.reference.WriterEpoch-- },
		"parent mismatch":     func(tip *solanaSourceTip) { tip.observation.Reference.Block.ParentHash = old.Block.Hash },
		"witness parent slot": func(tip *solanaSourceTip) { tip.source.hasFinalizedWitness = true },
	} {
		t.Run(field, func(t *testing.T) {
			bad := *primary
			mutate(&bad)
			current := [3]*solanaSourceTip{primary}
			if complete, err := acceptSolanaSourceTip(&current, &bad, "primary", "backup"); err != nil || complete || current[0] != nil {
				t.Fatalf("unpaired primary preserved an older anchor: %v %v", complete, err)
			}
			if complete, err := acceptSolanaSourceTip(&current, first, "primary", "backup"); err == nil ||
				err.Error() != "EVIDENCE_SOLANA_SOURCE_TIP_PRIMARY_PAIR_REQUIRED" || complete {
				t.Fatalf("backup accepted without a qualified primary: %v %v", complete, err)
			}
		})
	}

	// The later tip can have the same parent as the measured primary even when
	// an earlier backup publication of that very Bank was missed.
	missed := *first
	missed.previous = position(first)
	missed.observation.BeginOffset, missed.observation.NextOffset = 21, 24
	missed.observation.Reference.JournalSeq++
	if complete, err := acceptSolanaSourceTip(&tips, &missed, "primary", "backup"); err == nil || complete || tips[1] != nil {
		t.Fatalf("accepted backup despite an earlier physical serving tip: %v %v", complete, err)
	}
	if complete, err := acceptSolanaSourceTip(&tips, first, "primary", "backup"); err != nil || complete || tips[1] != first {
		t.Fatalf("first backup rejected: %v %v", complete, err)
	}
	for field, mutate := range map[string]func(*solanaSourceTip){
		"journal gap":  func(tip *solanaSourceTip) { tip.observation.Reference.JournalSeq++ },
		"writer epoch": func(tip *solanaSourceTip) { tip.observation.Reference.WriterEpoch++ },
		"holder":       func(tip *solanaSourceTip) { tip.observation.HolderSHA256 = "other" },
		"parent slot":  func(tip *solanaSourceTip) { tip.source.hasFinalizedWitness = true; tip.source.parentSlot = 0 },
	} {
		t.Run(field, func(t *testing.T) {
			bad := *continued
			mutate(&bad)
			if complete, err := acceptSolanaSourceTip(&tips, &bad, "primary", "backup"); err == nil || complete || tips[2] != nil {
				t.Fatalf("invalid backup continuation accepted: %v %v", complete, err)
			}
		})
	}
	if complete, err := acceptSolanaSourceTip(&tips, continued, "primary", "backup"); err != nil || !complete || tips[2] != continued {
		t.Fatalf("consecutive backup rejected: %v %v", complete, err)
	}
}

func TestSolanaSourceTipsReadNativeSourceWithOptionalWitness(t *testing.T) {
	ref, _ := solanaRetainedPairRefs()
	witness := map[string]any{
		"source_sha256": strings.Repeat("2", 64), "slot": ref.Block.Number, "blockhash": ref.Block.Hash,
		"parent_slot": ref.Block.Number - 1, "previous_blockhash": ref.Block.ParentHash,
	}
	value := map[string]any{
		"version": 1, "kind": "YELLOWSTONE_INDEPENDENT_VERSIONED_BANK", "source_id": "native_primary",
		"session_id": "wal-0123-gc1", "catalog_identity": strings.Repeat("1", 64), "finalized_witness": nil,
	}
	read := func() (solanaTipSource, error) {
		raw, _ := json.Marshal(value)
		return readSolanaTipSource(string(raw), ref.Block)
	}
	if got, err := read(); err != nil || got.id != "native_primary" || got.hasFinalizedWitness {
		t.Fatalf("native source with missing witness: %+v %v", got, err)
	}
	value["finalized_witness"] = witness
	if got, err := read(); err != nil || !got.hasFinalizedWitness || got.parentSlot != ref.Block.Number-1 {
		t.Fatalf("bound witness not recognized: %+v %v", got, err)
	}
	witness["previous_blockhash"] = "wrong-parent"
	if _, err := read(); err == nil {
		t.Fatal("accepted a present witness for the wrong parent")
	}
	if solanaTipObject([]byte(`{"source_id":"primary","source_id":"backup"}`)) != nil {
		t.Fatal("accepted duplicate source identity keys")
	}
}
