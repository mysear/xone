package service

import (
	"fmt"
	"io"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"xone/chain-parser-go/internal/reducer"
)

func TestStorageMetricsOnlineStoreBeforeReady(t *testing.T) {
	cfg := startupIsolationConfig(t)
	source := testSnapshotSource(t)
	s, err := NewWithSource(cfg, source)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	chain := cfg.Config.Chains[0]
	store := s.stores[chain.Key]
	snapshot, err := source(t.Context(), chain)
	if err != nil {
		t.Fatal(err)
	}
	if err := store.InstallBaseline(snapshot); err != nil {
		t.Fatal(err)
	}
	store.Suspend()
	m, ok := store.StorageMetrics()
	if !ok || m.WALBytesWritten == 0 {
		t.Fatal("expected a persisted baseline")
	}
	w := httptest.NewRecorder()
	s.Handler().ServeHTTP(w, httptest.NewRequest("GET", "/metrics", nil))
	if w.Code != 200 {
		t.Fatal(w.Code)
	}
	body := w.Body.String()
	for name, value := range map[string]any{
		"wal_written_bytes_total":  m.WALBytesWritten,
		"wal_disk_bytes":           m.WALDiskBytes,
		"disk_bytes":               m.DiskBytes,
		"flushes_total":            m.FlushCount,
		"flushes_in_progress":      m.FlushInProgress,
		"compactions_total":        m.CompactionCount,
		"compactions_in_progress":  m.CompactionInProgress,
		"compaction_seconds_total": fmt.Sprintf("%.9f", m.CompactionDuration.Seconds()),
		"compaction_debt_bytes":    m.CompactionDebtBytes,
	} {
		line := fmt.Sprintf("xone_pebble_%s{chain=%q} %v\n", name, chain.Key, value)
		if strings.Count(body, line) != 1 {
			t.Fatalf("want exactly one %q in %s", line, body)
		}
	}
}

func TestStorageMetricsSlowScrapeDoesNotBlockClose(t *testing.T) {
	store, err := reducer.Open(t.TempDir(), "chain-parser-go", 1, 128)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	s := &Service{stores: map[string]*reducer.Store{"evm:56": store}}
	reader, writer := io.Pipe()
	defer reader.Close()
	go func() {
		defer writer.Close()
		s.writeStorageMetrics(writer)
	}()
	// A one-byte read leaves the first metric write blocked until Close.
	if _, err := reader.Read(make([]byte, 1)); err != nil {
		t.Fatal(err)
	}
	done := make(chan error, 1)
	go func() { done <- store.Close() }()
	select {
	case err := <-done:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("slow metrics reader blocked store close")
	}
	var out strings.Builder
	s.writeStorageMetrics(&out)
	if out.Len() != 0 {
		t.Fatal("closed store reported metrics", out.String())
	}
}
