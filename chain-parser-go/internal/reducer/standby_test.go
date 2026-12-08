package reducer

import (
	"context"
	"testing"

	"xone/chain-parser-go/internal/journal"
)

func TestStandbyCheckpointPersistsBarrierWithoutChangingOwnerState(t *testing.T) {
	path := t.TempDir()
	open := func() *Store {
		t.Helper()
		store, err := Open(path, "chain-parser-go", 1, 128)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { _ = store.Close() })
		return store
	}
	store := open()
	active := baseline(t)
	if err := store.InstallBaseline(active); err != nil {
		t.Fatal(err)
	}
	pending := journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: active}
	pending.Snapshot.Reference.OnlineGeneration++
	pending.Snapshot.Reference.WriterEpoch++
	pending.Snapshot.Reference.JournalSeq++
	if err := store.Prepare(pending); err != nil {
		t.Fatal(err)
	}
	barrier := journal.Unit{Kind: "REORG_BEGIN", Snapshot: active}
	barrier.Snapshot.Reference.CanonicalEpoch++
	barrier.Snapshot.Reference.JournalSeq++
	cp := StandbyCheckpoint{
		TopicID: "10000000000000000000000000000000", BeginOffset: 11,
		Cursor: journal.Cursor{Topic: "canonical.evm.test", Offset: 16}, Unit: barrier,
	}
	const limit = 1 << 20
	if err := store.SaveStandbyCheckpoint(context.Background(), cp, limit); err != nil {
		t.Fatal(err)
	}
	if current, ready := store.Current(); !ready || current.Reference != active.Reference {
		t.Fatal("standby write changed the active owner")
	}
	if err := store.Close(); err != nil {
		t.Fatal(err)
	}
	store = open()
	read, err := store.LoadStandbyCheckpoint(limit)
	if err != nil || read == nil || read.TopicID != cp.TopicID || read.BeginOffset != cp.BeginOffset || read.Cursor != cp.Cursor ||
		read.Unit.Kind != barrier.Kind || read.Unit.Snapshot.Reference != barrier.Snapshot.Reference {
		t.Fatalf("reopened standby checkpoint %+v, %v", read, err)
	}
	if store.DurableRef() != active.Reference || store.ReorgPending() {
		t.Fatal("standby barrier leaked into the active namespace")
	}
	if prepared, err := store.Prepared(); err != nil || prepared == nil || prepared.Snapshot.Reference != pending.Snapshot.Reference {
		t.Fatalf("active prepare changed: %+v, %v", prepared, err)
	}
}
