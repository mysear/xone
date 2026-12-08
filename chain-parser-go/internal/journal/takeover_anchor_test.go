package journal

import "testing"

func TestTakeoverTailAnchorBindsPositionDigestAndReorgSuffix(t *testing.T) {
	first := Unit{Kind: "REORG_BEGIN", Snapshot: fixture(t)}
	hash, err := first.CanonicalHash()
	if err != nil {
		t.Fatal(err)
	}
	const topic = "canonical.evm-31337.v1"
	position := UnitPosition{BeginOffset: 17, Cursor: Cursor{Topic: topic, Offset: 20}}
	anchor := TailAnchor{TopicID: "10000000000000000000000000000000", Position: position, UnitHash: hash}
	k := Kafka{Topic: topic, topicID: [16]byte{0x10}}
	if start, err := k.anchorScanStart(anchor, 3, 35); err != nil || start != 17 {
		t.Fatalf("expected shortened scan at retained BEGIN, got %d %v", start, err)
	}
	for _, start := range []int64{17, 18} {
		if _, err := k.anchorScanStart(anchor, start, 35); err == nil {
			t.Fatalf("unhelpful or cut anchor accepted at normal start %d", start)
		}
	}
	if _, err := k.anchorScanStart(anchor, 3, 19); err == nil {
		t.Fatal("anchor past committed end accepted")
	}
	wrongTopic := anchor
	wrongTopic.TopicID = "20000000000000000000000000000000"
	if _, err := k.anchorScanStart(wrongTopic, 3, 35); err == nil {
		t.Fatal("recreated topic accepted through old UUID")
	}
	if err := qualifyTailUnit(nil, first, position, &anchor); err != nil {
		t.Fatal(err)
	}
	for _, change := range []func(*TailAnchor){
		func(a *TailAnchor) { a.Position.BeginOffset++ },
		func(a *TailAnchor) { a.Position.Cursor.Offset++ },
		func(a *TailAnchor) { a.UnitHash = "wrong" },
	} {
		wrong := anchor
		change(&wrong)
		if err := qualifyTailUnit(nil, first, position, &wrong); err == nil {
			t.Fatal("wrong first unit evidence accepted")
		}
	}
	commit := first
	commit.Kind = "REORG_COMMIT"
	commit.Snapshot.Reference.JournalSeq++
	suffix := UnitPosition{BeginOffset: 21, Cursor: Cursor{Topic: topic, Offset: 24}}
	if err := qualifyTailUnit(&first, commit, suffix, &anchor); err != nil {
		t.Fatalf("matching reorg commit rejected: %v", err)
	}
	commit.Kind = "BLOCK_COMMIT"
	if err := qualifyTailUnit(&first, commit, suffix, &anchor); err == nil {
		t.Fatal("ordinary block hid a pending reorg after the certified anchor")
	}
}
