package observability

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"maps"
	"os"
	"os/exec"
	"strings"
	"sync"
	"syscall"
	"testing"
	"time"

	"xone/chain-parser-go/internal/config"
)

type sink struct {
	mu sync.Mutex
	b  bytes.Buffer
}

func (s *sink) Write(b []byte) (int, error) { s.mu.Lock(); defer s.mu.Unlock(); return s.b.Write(b) }
func TestRedactionAndSchema(t *testing.T) {
	var output sink
	l := New(&output, "chain-parser-go", "online", "release", "hash", config.Logging{Level: "info", Format: "json", Queue: 16, MaxBytes: 2048})
	l.Event("info", "baseline_committed", map[string]any{"chain_key": "evm:1", "authorization": "bearer-secret", "nested": map[string]any{"password": "dont-show"}})
	l.Close()
	if strings.Contains(output.b.String(), "bearer-secret") || strings.Contains(output.b.String(), "dont-show") {
		t.Fatal("secret leaked")
	}
	var event map[string]any
	if e := json.Unmarshal(bytes.TrimSpace(output.b.Bytes()), &event); e != nil {
		t.Fatal(e)
	}
	for _, k := range []string{"timestamp_ms", "service", "role", "level", "event", "config_release", "config_public_hash"} {
		if _, ok := event[k]; !ok {
			t.Fatal(k)
		}
	}
}

type blockedWriter struct {
	entered chan struct{}
	release chan struct{}
	once    sync.Once
}

func (w *blockedWriter) Write(b []byte) (int, error) {
	w.once.Do(func() { close(w.entered) })
	<-w.release
	return len(b), nil
}
func TestPressureIsBoundedAndDropsVisible(t *testing.T) {
	w := &blockedWriter{entered: make(chan struct{}), release: make(chan struct{})}
	l := New(w, "chain-parser-go", "online", "release", "hash", config.Logging{Level: "info", Format: "json", Queue: 1, MaxBytes: 2048})
	l.Event("info", "first", nil)
	<-w.entered
	for range 100 {
		l.Event("info", "pressure", nil)
	}
	if l.Dropped.Load() == 0 {
		t.Fatal("no visible drops")
	}
	close(w.release)
	l.Close()
}
func TestStorageLoggerUsesConfiguredStructuredStream(t *testing.T) {
	var output sink
	l := New(&output, "chain-parser-go", "online", "r", "h", config.Logging{Level: "debug", Format: "json", Queue: 4, MaxBytes: 2048})
	PebbleLogger{Log: l}.Infof("WAL replay %s", "first\nsecond")
	l.Close()
	var event map[string]any
	if e := json.Unmarshal(bytes.TrimSpace(output.b.Bytes()), &event); e != nil {
		t.Fatal(e)
	}
	if event["event"] != "state_store_event" {
		t.Fatal(event)
	}
}

func TestPebbleFatalReportsTypedStorageErrnoWithoutErrorText(t *testing.T) {
	const childMode = "XONE_OBSERVABILITY_PEBBLE_FATAL_FIXTURE"
	const privatePath = "/internal/private-state/000004.log"
	const commitFormat = "pebble: fatal commit error: %v"
	if mode := os.Getenv(childMode); mode != "" {
		logger := PebbleLogger{Log: New(io.Discard, "chain-parser-go", "online", "r", "h", config.Logging{
			Level: "debug", Format: "json", Queue: 4, MaxBytes: 2048,
		})}
		switch mode {
		case "typed":
			err := &os.PathError{Op: "write", Path: privatePath, Err: syscall.EFBIG}
			logger.Fatalf(commitFormat, fmt.Errorf("WAL append: %w", err))
		case "untyped":
			logger.Fatalf(commitFormat, errors.New("write "+privatePath+": EFBIG file too large"))
		case "unknown-operation":
			logger.Fatalf("other operation: pebble: fatal commit error: %v", errors.New(privatePath))
		default:
			t.Fatalf("unknown subprocess fixture %q", mode)
		}
		t.Fatal("Pebble Fatalf returned")
	}

	for _, tc := range []struct {
		mode string
		want map[string]string
	}{
		{"typed", map[string]string{"error_code": "STATE_STORE_FATAL", "storage_operation": "commit", "io_errno": "EFBIG"}},
		{"untyped", map[string]string{"error_code": "STATE_STORE_FATAL", "storage_operation": "commit"}},
		{"unknown-operation", map[string]string{"error_code": "STATE_STORE_FATAL"}},
	} {
		t.Run(tc.mode, func(t *testing.T) {
			ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
			defer cancel()
			child := exec.CommandContext(ctx, os.Args[0], "-test.run=^TestPebbleFatalReportsTypedStorageErrnoWithoutErrorText$")
			child.Env = append(os.Environ(), childMode+"="+tc.mode)
			_, err := child.Output()
			var exit *exec.ExitError
			if !errors.As(err, &exit) || exit.ExitCode() != 1 {
				t.Fatalf("fatal subprocess exit: %v", err)
			}
			if bytes.Contains(exit.Stderr, []byte(privatePath)) || bytes.Contains(exit.Stderr, []byte("file too large")) {
				t.Fatal("fatal storage log exposed raw error text")
			}
			var event struct {
				Name   string            `json:"event"`
				Level  string            `json:"level"`
				Fields map[string]string `json:"fields"`
			}
			if err := json.Unmarshal(exit.Stderr, &event); err != nil {
				t.Fatal(err)
			}
			if event.Name != "state_store_fatal" || event.Level != "error" || !maps.Equal(event.Fields, tc.want) {
				t.Fatalf("unexpected storage event: %+v", event)
			}
		})
	}
}
