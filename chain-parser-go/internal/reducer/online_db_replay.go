//go:build xone_compaction_replay

package reducer

import (
	"encoding/json"
	"errors"
	"io"
	"os"
	"path/filepath"
	"regexp"
	"sync"
	"time"

	"github.com/cockroachdb/pebble"
)

// Only the local eight-chain update replay may open these databases. No
// additional writes, manual compactions or control endpoints are installed.
const (
	replayOutput = "XONE_COMPACTION_REPLAY_DIR"
	replayLimit  = 1024
)

var replayDBName = regexp.MustCompile(`^evm-[1-9][0-9]*$`)

type onlineDB struct {
	*pebble.DB
	trace *replayTrace
	file  replayFile
}

type replayFile interface {
	io.WriteCloser
	Name() string
	Sync() error
}

type replayCompaction struct {
	JobID        int    `json:"job_id"`
	Reason       string `json:"reason"`
	Start        int64  `json:"start_unix_ns"`
	End          int64  `json:"end_unix_ns"`
	Duration     int64  `json:"duration_ns"`
	InputTables  int    `json:"input_tables"`
	OutputTables int    `json:"output_tables"`
	InputBytes   uint64 `json:"input_bytes"`
	OutputBytes  uint64 `json:"output_bytes"`
	OutputLevel  int    `json:"output_level"`
	Success      bool   `json:"success"`
}

type replayTrace struct {
	SchemaVersion int                `json:"schema_version"`
	Database      string             `json:"database"`
	PID           int                `json:"pid"`
	MemTableBytes uint64             `json:"memtable_bytes"`
	L0Threshold   int                `json:"l0_threshold"`
	Events        []replayCompaction `json:"events"`
	Complete      bool               `json:"complete"`

	mu      sync.Mutex
	starts  map[int]int64
	invalid bool
}

// Pebble invokes these callbacks under its DB mutex. Never perform I/O
// here or retain metadata that references a table or any of its keys.
func (t *replayTrace) begin(i pebble.CompactionInfo) {
	t.mu.Lock()
	defer t.mu.Unlock()
	if _, exists := t.starts[i.JobID]; exists || len(t.Events)+len(t.starts) >= replayLimit {
		t.invalid = true
		return
	}
	t.starts[i.JobID] = time.Now().UnixNano()
}

func (t *replayTrace) end(i pebble.CompactionInfo) {
	end := time.Now().UnixNano()
	t.mu.Lock()
	defer t.mu.Unlock()
	start, ok := t.starts[i.JobID]
	delete(t.starts, i.JobID)
	if !ok || !i.Done || start >= end {
		t.invalid = true
		return
	}
	event := replayCompaction{JobID: i.JobID, Start: start, End: end, Duration: i.Duration.Nanoseconds(),
		Reason: i.Reason, OutputLevel: i.Output.Level, Success: i.Err == nil}
	for _, level := range i.Input {
		for _, table := range level.Tables {
			event.InputTables++
			event.InputBytes += table.Size
		}
	}
	for _, table := range i.Output.Tables {
		event.OutputTables++
		event.OutputBytes += table.Size
	}
	t.Events = append(t.Events, event)
}

func openOnlineDB(path string, logger pebble.Logger) (*onlineDB, error) {
	out := os.Getenv(replayOutput)
	name := filepath.Base(path)
	state := filepath.Dir(path)
	root := filepath.Dir(filepath.Dir(state))
	validRoot, _ := filepath.Match("xone-update-?*", filepath.Base(root))
	if !filepath.IsAbs(out) || !replayDBName.MatchString(name) ||
		!validRoot || filepath.Dir(root) != filepath.Clean(os.TempDir()) ||
		state != filepath.Join(root, "chain-parser-go", "state") {
		return nil, errors.New("COMPACTION_REPLAY_PATH")
	}
	// The replay owns a new temporary root. Reject existing stores and
	// redirected directories even if this test binary is invoked by mistake.
	for _, dir := range []string{root, filepath.Dir(state), state} {
		if dir == state {
			if err := os.Mkdir(dir, 0700); err != nil && !os.IsExist(err) {
				return nil, errors.New("COMPACTION_REPLAY_ROOT")
			}
		}
		info, err := os.Lstat(dir)
		if err != nil || !info.IsDir() {
			return nil, errors.New("COMPACTION_REPLAY_ROOT")
		}
	}
	if os.Mkdir(path, 0700) != nil {
		return nil, errors.New("COMPACTION_REPLAY_NEW_STORE_REQUIRED")
	}
	if _, err := os.Lstat(filepath.Join(out, name+".json")); !os.IsNotExist(err) {
		return nil, errors.New("COMPACTION_REPLAY_OUTPUT")
	}
	file, err := os.CreateTemp(out, "."+name+"-*.tmp")
	if err != nil {
		return nil, errors.New("COMPACTION_REPLAY_OUTPUT")
	}
	trace := &replayTrace{SchemaVersion: 1, Database: name, PID: os.Getpid(), MemTableBytes: 64 << 10,
		L0Threshold: 1, Events: []replayCompaction{}, starts: make(map[int]int64)}
	db, err := pebble.Open(path, &pebble.Options{
		Logger: logger, MemTableSize: trace.MemTableBytes, L0CompactionThreshold: trace.L0Threshold,
		EventListener: &pebble.EventListener{CompactionBegin: trace.begin, CompactionEnd: trace.end},
	})
	if err != nil {
		file.Close()
		os.Remove(file.Name())
		return nil, errors.New("COMPACTION_REPLAY_OPEN")
	}
	return &onlineDB{DB: db, trace: trace, file: file}, nil
}

func (db *onlineDB) Close() error {
	err := db.DB.Close()
	t := db.trace
	t.mu.Lock()
	defer t.mu.Unlock()
	t.Complete = err == nil && !t.invalid && len(t.starts) == 0
	tmp := db.file.Name()
	defer os.Remove(tmp)
	writeErr := json.NewEncoder(db.file).Encode(t)
	syncErr := db.file.Sync()
	closeErr := db.file.Close()
	// Service.Close may ignore errors. Publish only fully persisted reports.
	// Link is atomic and cannot replace a concurrently published report.
	if t.Complete && writeErr == nil && syncErr == nil && closeErr == nil &&
		os.Link(tmp, filepath.Join(filepath.Dir(tmp), t.Database+".json")) == nil {
		return nil
	}
	_, _ = os.Stderr.WriteString("COMPACTION_REPLAY_INCOMPLETE\n")
	return errors.New("COMPACTION_REPLAY_INCOMPLETE")
}
