package service

import (
	"bytes"
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"slices"
	"testing"
	"time"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/journal"
)

func TestParserAuthReadinessAndBaseline(t *testing.T) {
	cfg, e := config.Load("../../config/config-test.yaml", "chain-parser-go")
	if e != nil {
		t.Fatal(e)
	}
	cfg.Config.State.Path = t.TempDir()
	cfg.Token = "unit-test-explicit-api-token-12345"
	s, e := NewWithSource(cfg, testSnapshotSource(t))
	if e != nil {
		t.Fatal(e)
	}
	defer s.Close()
	if e = s.Start(context.Background()); e != nil {
		t.Fatal(e)
	}
	h := s.Handler()
	req := httptest.NewRequest("GET", "/internal/chains/evm:31337/baseline", nil)
	w := httptest.NewRecorder()
	h.ServeHTTP(w, req)
	if w.Code != http.StatusUnauthorized {
		t.Fatal(w.Code)
	}
	req = httptest.NewRequest("GET", "/internal/chains/evm:31337/baseline", nil)
	req.Header.Set("Authorization", "Bearer "+cfg.Token)
	w = httptest.NewRecorder()
	h.ServeHTTP(w, req)
	if w.Code != 200 {
		t.Fatal(w.Code, w.Body.String())
	}
}

func testSnapshotSource(t *testing.T) SnapshotSource {
	t.Helper()
	raw, e := os.ReadFile("../../test/fixtures/evm/baseline.json")
	if e != nil {
		t.Fatal(e)
	}
	return func(context.Context, config.Chain) (domain.Snapshot, error) {
		var s domain.Snapshot
		e := json.Unmarshal(raw, &s)
		return s, e
	}
}

func TestParserWithoutConfiguredAuthNeedsNoDevelopmentCredential(t *testing.T) {
	cfg, e := config.Load("../../config/config-test.yaml", "chain-parser-go")
	if e != nil {
		t.Fatal(e)
	}
	cfg.Config.State.Path = t.TempDir()
	s, e := NewWithSource(cfg, testSnapshotSource(t))
	if e != nil {
		t.Fatal(e)
	}
	defer s.Close()
	if e = s.Start(context.Background()); e != nil {
		t.Fatal(e)
	}
	response := httptest.NewRecorder()
	s.Handler().ServeHTTP(response, httptest.NewRequest("GET", "/internal/chains/evm:31337/baseline", nil))
	if response.Code != http.StatusOK {
		t.Fatal(response.Code, response.Body.String())
	}
	response = httptest.NewRecorder()
	s.Handler().ServeHTTP(response, httptest.NewRequest("GET", "/health/ready", nil))
	if response.Code != http.StatusOK {
		t.Fatal("parser readiness must use its baseline freshness limit", response.Code, response.Body.String())
	}
}

func TestParserReadinessUsesParserFreshnessWithoutRoutingConfig(t *testing.T) {
	cfg, e := config.Load("../../config/config-test.yaml", "chain-parser-go")
	if e != nil {
		t.Fatal(e)
	}
	cfg.Config.State.Path = t.TempDir()
	cfg.Config.Routing.MaxAge = 0
	s, e := NewWithSource(cfg, testSnapshotSource(t))
	if e != nil {
		t.Fatal(e)
	}
	defer s.Close()
	if e = s.Start(context.Background()); e != nil {
		t.Fatal(e)
	}
	response := httptest.NewRecorder()
	s.Handler().ServeHTTP(response, httptest.NewRequest("GET", "/health/ready", nil))
	if response.Code != http.StatusOK {
		t.Fatal("parser readiness depends on omitted router config", response.Code, response.Body.String())
	}
}

func TestParserReadHandlersRejectExpiredCurrentScopeWithoutChangingHistory(t *testing.T) {
	for _, perChain := range []bool{false, true} {
		name := "global"
		if perChain {
			name = "per-chain"
		}
		t.Run(name, func(t *testing.T) { checkExpiredCurrentScope(t, perChain) })
	}
}

func checkExpiredCurrentScope(t *testing.T, perChain bool) {
	cfg, err := config.Load("../../config/config-test.yaml", "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	cfg.Config.State.Path = t.TempDir()
	cfg.Config.Startup.MaxAge = uint64(time.Minute.Milliseconds())
	remote := &config.CheckpointStore{BaseURL: "http://127.0.0.1:1/checkpoints", AllowPlaintext: true}
	cfg.Config.Journal.CheckpointStore = remote
	cfg.Config.Journal.SourceAuthTokens = map[string]string{remote.BaseURL: "test-checkpoint-token"}
	oldChain, healthyChain := cfg.Config.Chains[0], cfg.Config.Chains[0]
	healthyChain.Key = "evm:31338"
	if perChain {
		oldChain.MaxStateAgeMS = new(cfg.Config.Startup.MaxAge)
		cfg.Config.Startup.MaxAge = uint64((10 * time.Minute).Milliseconds())
	}
	cfg.Config.Chains = []config.Chain{oldChain, healthyChain}
	s, err := New(cfg)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(s.Close)

	source := testSnapshotSource(t)
	cursor := journal.Cursor{Topic: "test-freshness", Offset: 1}
	install := func(chain config.Chain, blockTime time.Time) domain.Snapshot {
		t.Helper()
		snapshot, err := source(context.Background(), chain)
		if err != nil {
			t.Fatal(err)
		}
		snapshot.Reference.Block.ChainKey = chain.Key
		snapshot.Reference.Block.TimestampMS = uint64(blockTime.UnixMilli())
		for i := range snapshot.Pools {
			snapshot.Pools[i].ChainKey = chain.Key
		}
		store := s.stores[chain.Key]
		if err := store.Prepare(journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: snapshot}); err != nil {
			t.Fatal(err)
		}
		if err := store.ApplyPrepared(cursor); err != nil {
			t.Fatal(err)
		}
		return snapshot
	}
	handler := s.Handler()
	read := func(path string) *httptest.ResponseRecorder {
		response := httptest.NewRecorder()
		handler.ServeHTTP(response, httptest.NewRequest(http.MethodGet, path, nil))
		return response
	}

	now := time.Now()
	old := install(oldChain, now.Add(-2*time.Minute))
	if response := read("/health/ready"); response.Code != http.StatusServiceUnavailable {
		t.Fatal("expired scope qualified process readiness", response.Code, response.Body.String())
	}
	healthyTime := now
	if perChain {
		healthyTime = now.Add(-2 * time.Minute)
	}
	healthy := install(healthyChain, healthyTime)
	if response := read("/health/ready"); response.Code != http.StatusOK {
		t.Fatal("expired chain disturbed a healthy chain", response.Code, response.Body.String())
	}

	prefix := "/internal/chains/" + oldChain.Key
	for _, tc := range []struct{ path, code string }{
		{"/baseline", "CHAIN_NOT_READY"},
		{"/bootstrap", "BOOTSTRAP_NOT_READY"},
		{"/checkpoint-catalog", "CHECKPOINT_CATALOG_NOT_READY"},
		{"/checkpoint-recovery-catalog", "CHECKPOINT_CATALOG_NOT_READY"},
	} {
		response := read(prefix + tc.path)
		var result struct {
			Error string `json:"error"`
		}
		if response.Code != http.StatusServiceUnavailable || json.Unmarshal(response.Body.Bytes(), &result) != nil || result.Error != tc.code {
			t.Fatal(tc.path, response.Code, response.Body.String())
		}
	}
	var status struct {
		Ready       bool               `json:"ready"`
		Reference   domain.SnapshotRef `json:"snapshot_ref"`
		HistoryGaps []domain.Gap       `json:"history_gaps"`
	}
	if response := read(prefix + "/status"); response.Code != http.StatusOK || json.Unmarshal(response.Body.Bytes(), &status) != nil ||
		status.Ready || status.Reference != old.Reference || !slices.Equal(status.HistoryGaps, old.HistoryGaps) {
		t.Fatal("stale status lost diagnostics or remained ready", response.Code, response.Body.String())
	}
	var records []domain.Record
	if response := read(prefix + "/journal?after=0"); response.Code != http.StatusOK || json.Unmarshal(response.Body.Bytes(), &records) != nil ||
		len(records) != 1 || records[0].Reference != old.Reference {
		t.Fatal("expired snapshot changed durable journal", response.Code, response.Body.String())
	}
	var maxRecords []domain.Record
	if response := read(prefix + "/journal?after=18446744073709551615"); response.Code != http.StatusOK || json.Unmarshal(response.Body.Bytes(), &maxRecords) != nil || len(maxRecords) != 0 {
		t.Fatal("max journal cursor did not return an empty page", response.Code, response.Body.String())
	}
	stored, err := s.stores[oldChain.Key].Bootstrap()
	if err != nil || stored.Snapshot.Reference != old.Reference || stored.Cursor != cursor {
		t.Fatal("read-side freshness changed the durable cursor", stored.Cursor, err)
	}

	prefix = "/internal/chains/" + healthyChain.Key
	if response := read(prefix + "/status"); response.Code != http.StatusOK || json.Unmarshal(response.Body.Bytes(), &status) != nil ||
		!status.Ready || status.Reference != healthy.Reference {
		t.Fatal("separate healthy chain is not ready", response.Code, response.Body.String())
	}
	var baseline domain.Snapshot
	if response := read(prefix + "/baseline"); response.Code != http.StatusOK || json.Unmarshal(response.Body.Bytes(), &baseline) != nil ||
		baseline.Reference != healthy.Reference {
		t.Fatal("separate healthy baseline is unavailable", response.Code, response.Body.String())
	}
	wire, err := journal.EncodeBootstrap(journal.Bootstrap{Snapshot: healthy, Cursor: cursor})
	if err != nil {
		t.Fatal(err)
	}
	if response := read(prefix + "/bootstrap"); response.Code != http.StatusOK || !bytes.Equal(response.Body.Bytes(), wire) {
		t.Fatal("separate healthy bootstrap is unavailable", response.Code)
	}
}
