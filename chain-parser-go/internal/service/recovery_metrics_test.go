package service

import (
	"context"
	"fmt"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
	"xone/chain-parser-go/internal/bootstrap"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

func TestBaselineClockTracksCommittedAnchorAcrossDeltas(t *testing.T) {
	b := scopeBaseline{source: "CURRENT_CHAIN_STATE", anchor: bootstrap.ScopeAnchor{TimestampMS: 100, Cursor: 5, Hash: "first"}}
	ref := domain.SnapshotRef{JournalSeq: 6, Block: domain.BlockRef{TimestampMS: 190, Hash: "next"}}
	if age, ok := b.age(ref, 200); !ok || age != 100 {
		t.Fatal("incremental publish reset baseline age", age)
	}
	for _, seq := range []uint64{4, 5} {
		ref.JournalSeq = seq
		if _, ok := b.age(ref, 200); ok {
			t.Fatal("reported baseline against older or conflicting reference", seq)
		}
	}
	ref.Block.Hash = "first"
	if age, ok := b.age(ref, 99); !ok || age != 0 {
		t.Fatal("negative baseline age", age)
	}
}

func TestRecoveryMetricsRecordFirstQualifiedScopeAndDoNotWaitForHistory(t *testing.T) {
	cfg, e := config.Load("../../config/config-test.yaml", "chain-parser-go")
	if e != nil {
		t.Fatal(e)
	}
	cfg.Config.State.Path = t.TempDir()
	source := func(ctx context.Context, ch config.Chain) (domain.Snapshot, error) {
		snapshot, e := testSnapshotSource(t)(ctx, ch)
		snapshot.Reference.Block.TimestampMS = uint64(time.Now().UnixMilli())
		return snapshot, e
	}
	service, e := NewWithSource(cfg, source)
	if e != nil {
		t.Fatal(e)
	}
	defer service.Close()
	scrape := func() string {
		w := httptest.NewRecorder()
		service.Handler().ServeHTTP(w, httptest.NewRequest("GET", "/metrics", nil))
		return w.Body.String()
	}
	if strings.Contains(scrape(), "xone_first_qualified_snapshot_seconds") {
		t.Fatal("first scope metric fabricated before qualification")
	}
	if e = service.Start(context.Background()); e != nil {
		t.Fatal(e)
	}
	body := scrape()
	if strings.Contains(body, "xone_startup_to_target_scope_ready_seconds") || strings.Contains(body, "xone_startup_to_live_subscription_seconds") {
		t.Fatal("empty target or HTTP polling counted as a startup milestone", body)
	}
	expectedSnapshot, err := testSnapshotSource(t)(context.Background(), cfg.Config.Chains[0])
	if err != nil {
		t.Fatal(err)
	}
	for _, expected := range []string{`xone_first_qualified_snapshot_seconds{chain="evm:31337"}`, fmt.Sprintf(`xone_target_scope_pool_count{chain="evm:31337"} %d`, len(expectedSnapshot.Pools)), `xone_scope_restore_success_total{chain="evm:31337"} 1`} {
		if !strings.Contains(body, expected) {
			t.Fatal("missing actual recovery metric", expected, body)
		}
	}
}

func TestConfiguredScopeMembershipAndRestart(t *testing.T) {
	cfg := startupIsolationConfig(t)
	cfg.Config.History.Enabled = false
	source := testSnapshotSource(t)
	chain := &cfg.Config.Chains[0]
	snapshot, err := source(t.Context(), *chain)
	if err != nil {
		t.Fatal(err)
	}
	for _, pool := range snapshot.Pools {
		chain.Pools = append(chain.Pools, config.PoolConfig{ID: pool.PoolID, Protocol: pool.Protocol, Token0: pool.Token0, Token1: pool.Token1})
	}
	stats := newScopeRestoreStats(*chain)
	wrong := append([]domain.Pool(nil), snapshot.Pools...)
	wrong[0].PoolID = "other"
	if stats.coversTarget(wrong) || !stats.coversTarget(append(wrong, snapshot.Pools[0])) {
		t.Fatal("target coverage must be based on membership, not just a count")
	}
	for range 2 {
		s, err := NewWithSource(cfg, source)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(s.Close)
		scrape := func() string {
			var out strings.Builder
			s.writeRecoveryMetrics(&out)
			return out.String()
		}
		const target = "xone_startup_to_target_scope_ready_seconds"
		if body := scrape(); strings.Contains(body, target) || strings.Contains(body, "xone_online_state_age_seconds") || strings.Contains(body, "xone_baseline_source_info") {
			t.Fatal("a stored baseline cannot qualify the new process", body)
		}
		if err := s.Start(t.Context()); err != nil {
			t.Fatal(err)
		}
		ready := s.scopeRecoveryStatus(chain.Key)
		if ready["baseline_source"] != "INJECTED_SNAPSHOT" || ready["baseline_age_ms"] != ready["online_state_age_ms"] ||
			ready["bounded_tail_bytes"] != uint64(0) || !strings.Contains(scrape(), `xone_bounded_tail_bytes{chain="evm:31337"} 0`) {
			t.Fatal("same-anchor baseline must not charge the entire account image as tail replay", ready)
		}
		before := ready["startup_to_target_scope_ready_ms"]
		if before == nil || ready["active_scope_pool_count"] != len(snapshot.Pools) ||
			!strings.Contains(scrape(), target) {
			t.Fatal("missing configured scope milestone", ready)
		}
		store := s.stores[chain.Key]
		store.SetAuthorityDeadline(time.Now().Add(-time.Second))
		if body := scrape(); strings.Contains(body, "xone_online_generation") || strings.Contains(body, "xone_online_state_age_seconds") ||
			strings.Contains(body, "xone_baseline_") || strings.Contains(body, "xone_bounded_tail_bytes") ||
			!strings.Contains(body, `xone_active_scope_pool_count{chain="evm:31337"} 0`) || !strings.Contains(body, target) {
			t.Fatal("expired authority must suppress only current metrics", body)
		}
		store.SetAuthorityDeadline(time.Time{})
		store.Suspend()
		if after := s.scopeRecoveryStatus(chain.Key); after["active_scope_pool_count"] != 0 ||
			after["baseline_source"] != nil || after["baseline_age_ms"] != nil || after["bounded_tail_bytes"] != nil ||
			after["online_state_age_ms"] != nil || after["startup_to_target_scope_ready_ms"] != before {
			t.Fatal("suspension changed startup history or kept stale metrics", after)
		}
		s.Close()
	}
}
