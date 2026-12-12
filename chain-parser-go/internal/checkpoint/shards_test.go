package checkpoint

import (
	"context"
	"encoding/json"
	"fmt"
	"testing"
	"time"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/journal"
)

func largeBootstrap(t *testing.T) journal.Bootstrap {
	boot := bootstrapFixture(t)
	for i := 100; i < 12100; i++ {
		p := boot.Snapshot.Pools[0]
		p.PoolID = fmt.Sprintf("0x%040x", i)
		boot.Snapshot.Pools = append(boot.Snapshot.Pools, p)
	}
	scope, err := domain.ScopeHash(boot.Snapshot.Pools)
	if err != nil {
		t.Fatal(err)
	}
	boot.Snapshot.Reference.ScopeHash = scope
	return boot
}

func TestRemoteShardedCheckpoint(t *testing.T) {
	f, server := objectStore(t)
	r := remoteFixture(t, server.URL+"/bucket", 30*time.Second)
	boot := largeBootstrap(t)
	pub, err := WriteBootstrap(t.TempDir(), boot, r.maxBytes, nil)
	if err != nil {
		t.Fatal(err)
	}
	parts := pub.Manifest.parts("/bucket/public-v2/" + pub.Manifest.SHA256 + "/")
	if len(parts) < 2 {
		t.Fatal("missing parts")
	}
	ctx := context.Background()
	if _, err = r.Publish(ctx, pub, nil); err != nil {
		t.Fatal(err)
	}
	got, err := r.Fetch(ctx, pub.Manifest.SHA256, pub.ManifestSHA256)
	if err != nil || got.Cursor != boot.Cursor || len(got.Snapshot.Pools) != len(boot.Snapshot.Pools) {
		t.Fatal(err)
	}
	f.mu.Lock()
	f.objects[parts[1].url][0] ^= 1
	f.mu.Unlock()
	if _, err = r.Fetch(ctx, pub.Manifest.SHA256, pub.ManifestSHA256); err == nil {
		t.Fatal("corrupt shard accepted")
	}
	if _, err = r.Publish(ctx, pub, nil); err == nil {
		t.Fatal("immutable mismatch overwritten")
	}
}

func TestLegacyLargeBootstrapPreservesPinAndBudget(t *testing.T) {
	_, server := objectStore(t)
	r := remoteFixture(t, server.URL+"/bucket", 30*time.Second)
	boot := largeBootstrap(t)
	ctx := context.Background()
	dir := t.TempDir()
	p, err := PrepareBootstrap(dir, boot, r.maxBytes)
	if err != nil {
		t.Fatal(err)
	}
	if p.m.ShardHashes == "" {
		t.Fatal("not a large bootstrap")
	}
	p.m.ShardHashes = ""
	raw, err := json.Marshal(p.m)
	if err != nil {
		t.Fatal(err)
	}
	old, err := p.Write(nil)
	if err != nil {
		t.Fatal(err)
	}
	if _, err = r.Publish(ctx, old, nil); err != nil {
		t.Fatal(err)
	}
	budget := &config.CheckpointBudget{MaxBytes: 8 << 20, MaxFiles: 4, MaxEntries: 5}
	if _, err = AdmitBootstrap(dir, boot, r.maxBytes, r.base, budget, nil); err != nil {
		t.Fatal(err)
	}
	retry, err := WriteBootstrap(dir, boot, r.maxBytes, nil)
	if err != nil || retry.ManifestSHA256 != rawSHA(raw) {
		t.Fatal("local legacy pin changed", err)
	}
	current, err := r.Catalog(dir, boot)
	if err != nil || current.ManifestSHA256 != old.ManifestSHA256 {
		t.Fatal("catalog legacy pin changed", err)
	}
	fresh, err := PrepareBootstrap(t.TempDir(), boot, r.maxBytes)
	if err != nil {
		t.Fatal(err)
	}
	if err = fresh.ResolveRemote(ctx, r); err != nil {
		t.Fatal(err)
	}
	retry, err = fresh.Write(nil)
	if err != nil || retry.ManifestSHA256 != old.ManifestSHA256 {
		t.Fatal("remote legacy pin changed", err)
	}
	if _, err = r.Publish(ctx, retry, nil); err != nil {
		t.Fatal(err)
	}
}
