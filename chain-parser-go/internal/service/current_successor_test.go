package service

import (
	"context"
	"strings"
	"testing"
	"time"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

func TestCurrentSnapshotConcurrentChildCommit(t *testing.T) {
	cfg, err := config.Load("../../config/config-test.yaml", "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	cfg.Config.State.Path = t.TempDir()
	cfg.Config.Startup.MaxAge = 60_000
	s, err := New(cfg)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(s.Close)
	ctx := t.Context()
	parent, err := testSnapshotSource(t)(ctx, cfg.Config.Chains[0])
	if err != nil {
		t.Fatal(err)
	}
	parent.Reference.Block.TimestampMS = uint64(time.Now().UnixMilli())
	store := s.stores[parent.Reference.Block.ChainKey]
	if err := store.InstallBaseline(parent); err != nil {
		t.Fatal(err)
	}
	// Interleave the commit at the exact boundary between copying and checking.
	old, ready := store.Current()
	if !ready {
		t.Fatal("baseline not readable")
	}
	child := parent
	child.Reference.Block.Number++
	child.Reference.Block.ParentHash = parent.Reference.Block.Hash
	child.Reference.Block.Hash = "0x" + strings.Repeat("c", 64)
	child.Reference.JournalSeq++
	child.Pools[0].Reserve0 = "1000001"
	if err := store.Commit(child); err != nil {
		t.Fatal(err)
	}
	if s.canServeReference(ctx, old.Reference) {
		t.Fatal("obsolete reference authorized")
	}
	got, ok := s.checkedSnapshot(ctx, old)
	if !ok || got.Reference != child.Reference || got.Pools[0].Reserve0 != child.Pools[0].Reserve0 ||
		got.Pools[0].Reserve0 == old.Pools[0].Reserve0 {
		t.Fatal("concurrent commit did not return the complete successor", got.Reference, ok)
	}
	for name, change := range map[string]func(*domain.SnapshotRef){
		"writer":     func(r *domain.SnapshotRef) { r.WriterEpoch++ },
		"assignment": func(r *domain.SnapshotRef) { r.OwnerAssignmentVersion++ },
		"owner":      func(r *domain.SnapshotRef) { r.OwnerService = "other" },
		"scope":      func(r *domain.SnapshotRef) { r.ScopeHash = "other" },
		"generation": func(r *domain.SnapshotRef) { r.OnlineGeneration++ },
		"epoch":      func(r *domain.SnapshotRef) { r.CanonicalEpoch++ },
		"schema":     func(r *domain.SnapshotRef) { r.SchemaVersion++ },
		"adapter":    func(r *domain.SnapshotRef) { r.AdapterSetHash = "other" },
		"gap":        func(r *domain.SnapshotRef) { r.JournalSeq-- },
		"fork":       func(r *domain.SnapshotRef) { r.Block.Hash = "0x" + strings.Repeat("d", 64) },
		"expired":    func(r *domain.SnapshotRef) { r.Block.TimestampMS -= 120_000 },
	} {
		t.Run(name, func(t *testing.T) {
			stale := old
			change(&stale.Reference)
			if _, ok := s.checkedSnapshot(ctx, stale); ok {
				t.Fatal("unsafe successor accepted")
			}
		})
	}
	cancelled, cancel := context.WithCancel(ctx)
	cancel()
	if _, ok := s.checkedSnapshot(cancelled, old); ok {
		t.Fatal("cancelled read retried")
	}
	store.Suspend()
	if _, ok := s.checkedSnapshot(ctx, old); ok {
		t.Fatal("suspended state served")
	}
}
