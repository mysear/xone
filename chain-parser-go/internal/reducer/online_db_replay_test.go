//go:build xone_compaction_replay

package reducer

import (
	"bytes"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"testing"
	"time"

	"github.com/cockroachdb/pebble"
)

func replayPath(t *testing.T) string {
	t.Helper()
	root, err := os.MkdirTemp("", "xone-update-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(root) })
	parent := filepath.Join(root, "chain-parser-go")
	if err := os.Mkdir(parent, 0700); err != nil {
		t.Fatal(err)
	}
	return filepath.Join(parent, "state", "evm-8453")
}

type failingReplayFile struct {
	replayFile
	fail string
}

func (f failingReplayFile) Sync() error {
	if f.fail == "sync" {
		return errors.New("sync failed")
	}
	return f.replayFile.Sync()
}

func (f failingReplayFile) Close() error {
	err := f.replayFile.Close()
	if f.fail == "close" {
		return errors.New("close failed")
	}
	return err
}

func TestCompactionReplayFailureNeverPublishes(t *testing.T) {
	for _, fail := range []string{"sync", "close", "incomplete", "collision"} {
		t.Run(fail, func(t *testing.T) {
			out := t.TempDir()
			t.Setenv(replayOutput, out)
			db, err := openOnlineDB(replayPath(t), nil)
			if err != nil {
				t.Fatal(err)
			}
			db.file = failingReplayFile{db.file, fail}
			final := filepath.Join(out, "evm-8453.json")
			if _, err := os.Lstat(final); !os.IsNotExist(err) {
				t.Fatal("premature evidence")
			}
			if fail == "collision" {
				if err := os.WriteFile(final, []byte("other"), 0600); err != nil {
					t.Fatal(err)
				}
			}
			if fail == "incomplete" {
				db.trace.begin(pebble.CompactionInfo{JobID: 100})
			}
			if err := db.Close(); err == nil {
				t.Fatal("missing publication error")
			}
			if _, err := os.Lstat(db.file.Name()); !os.IsNotExist(err) {
				t.Fatal("staging file not cleaned up")
			}
			data, err := os.ReadFile(final)
			if fail == "collision" {
				if err != nil || string(data) != "other" {
					t.Fatal("overwrote existing evidence")
				}
			} else if !os.IsNotExist(err) {
				t.Fatal("published invalid evidence")
			}
		})
	}
}

func TestCompactionReplayRequiresOptInAndFreshFiles(t *testing.T) {
	path := replayPath(t)
	t.Setenv(replayOutput, "")
	reject := func(path string) {
		t.Helper()
		db, err := openOnlineDB(path, nil)
		if err == nil {
			db.Close()
			t.Fatal("unexpected replay database")
		}
	}
	reject(path)
	out := t.TempDir()
	t.Setenv(replayOutput, out)
	reject(filepath.Join(t.TempDir(), "chain-parser-go", "state", "evm-8453"))
	reject(filepath.Join(filepath.Dir(path), "other"))
	if err := os.MkdirAll(path, 0700); err != nil {
		t.Fatal(err)
	}
	reject(path)
	file := filepath.Join(out, "evm-8453.json")
	if err := os.WriteFile(file, []byte("existing"), 0600); err != nil {
		t.Fatal(err)
	}
	reject(replayPath(t))
	if b, err := os.ReadFile(file); err != nil || string(b) != "existing" {
		t.Fatal("replaced evidence")
	}
}

func TestCompactionReplayRealMerges(t *testing.T) {
	out := t.TempDir()
	t.Setenv(replayOutput, out)
	path := replayPath(t)
	db, err := openOnlineDB(path, nil)
	if err != nil {
		t.Fatal(err)
	}
	key := []byte("test-private-data")
	for i := range 6 {
		if err := db.Set(key, bytes.Repeat([]byte{byte(i)}, 128<<10), pebble.Sync); err != nil {
			db.Close()
			t.Fatal(err)
		}
	}
	deadline := time.Now().Add(10 * time.Second)
	for time.Now().Before(deadline) && db.Metrics().Compact.DefaultCount == 0 {
		time.Sleep(10 * time.Millisecond)
	}
	if err := db.Close(); err != nil {
		t.Fatal(err)
	}
	b, err := os.ReadFile(filepath.Join(out, "evm-8453.json"))
	if err != nil || bytes.Contains(b, key) || bytes.Contains(b, []byte(path)) {
		t.Fatal("missing or unsafe evidence")
	}
	var report replayTrace
	if err := json.Unmarshal(b, &report); err != nil {
		t.Fatal(err)
	}
	if report.PID != os.Getpid() || report.Database != "evm-8453" || !report.Complete ||
		report.MemTableBytes != 64<<10 || report.L0Threshold != 1 {
		t.Fatal("invalid replay metadata")
	}
	for _, e := range report.Events {
		if e.Success && e.Reason == "default" && e.InputTables >= 2 && e.InputBytes > 0 &&
			e.OutputTables > 0 && e.OutputBytes > 0 && e.JobID > 0 && e.Start < e.End && e.Duration > 0 {
			return
		}
	}
	t.Fatalf("missing automatic compaction: %+v", report.Events)
}

func TestCompactionReplayBoundedEvidence(t *testing.T) {
	trace := &replayTrace{starts: make(map[int]int64)}
	for job := range replayLimit + 1 {
		trace.begin(pebble.CompactionInfo{JobID: job})
	}
	if !trace.invalid || len(trace.starts) != replayLimit {
		t.Fatal("recording limit did not invalidate evidence")
	}
	trace.end(pebble.CompactionInfo{JobID: 1, Done: true, Err: errors.New("private failure")})
	data, err := json.Marshal(trace)
	if err != nil || bytes.Contains(data, []byte("private failure")) || trace.Events[0].Success {
		t.Fatal("compaction failure misreported")
	}
}
