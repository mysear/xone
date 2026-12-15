package reducer

import (
	"sync"
	"testing"

	"github.com/cockroachdb/pebble"
)

func TestStorageMetricsWALFlushAndCompaction(t *testing.T) {
	store, err := Open(t.TempDir(), "chain-parser-go", 1, 128)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	start, ok := store.StorageMetrics()
	if !ok {
		t.Fatal("no metrics for open database")
	}
	// Overlapping L0 tables exercise a real compaction, not just a WAL rotation.
	key := []byte("online/metrics-test")
	for _, value := range []string{"first", "second"} {
		if err := store.db.Set(key, []byte(value), pebble.Sync); err != nil {
			t.Fatal(err)
		}
		m, ok := store.StorageMetrics()
		if !ok || m.WALBytesWritten <= start.WALBytesWritten || m.WALDiskBytes == 0 || m.DiskBytes < m.WALDiskBytes {
			t.Fatalf("after write: %+v, initial: %+v", m, start)
		}
		if err := store.db.Flush(); err != nil {
			t.Fatal(err)
		}
	}
	if err := store.db.Compact([]byte("online/"), []byte("online0"), false); err != nil {
		t.Fatal(err)
	}
	m, ok := store.StorageMetrics()
	if !ok || m.FlushCount < start.FlushCount+2 || m.CompactionCount <= start.CompactionCount ||
		m.CompactionDuration <= start.CompactionDuration || m.DiskBytes <= m.WALDiskBytes {
		t.Fatalf("after compaction: %+v, initial: %+v", m, start)
	}
}

func TestStorageMetricsConcurrentClose(t *testing.T) {
	store, err := Open(t.TempDir(), "chain-parser-go", 1, 128)
	if err != nil {
		t.Fatal(err)
	}
	var ready, readers sync.WaitGroup
	for i := 0; i < 4; i++ {
		ready.Add(1)
		readers.Add(1)
		go func() {
			defer readers.Done()
			if _, ok := store.StorageMetrics(); !ok {
				t.Error("missing initial sample")
			}
			ready.Done()
			for j := 0; j < 100; j++ {
				if _, ok := store.StorageMetrics(); !ok {
					return
				}
			}
		}()
	}
	ready.Wait()
	if err := store.Close(); err != nil {
		t.Fatal(err)
	}
	readers.Wait()
	if m, ok := store.StorageMetrics(); ok || m != (StorageMetrics{}) {
		t.Fatalf("closed database produced a sample: %+v", m)
	}
}
