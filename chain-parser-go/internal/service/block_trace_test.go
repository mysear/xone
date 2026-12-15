package service

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
	"testing"
	"time"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/observability"
	"xone/chain-parser-go/internal/rpc"
)

func TestShutdownTracePreservesFailures(t *testing.T) {
	lifetime, shutdown := context.WithCancel(t.Context())
	defer shutdown()
	s := &Service{startup: &startupAttempt{lifetime: lifetime}, activeContext: lifetime}
	request, cancel := context.WithCancel(t.Context())
	defer cancel()
	op, finish, err := s.beginOperation(request)
	if err != nil {
		t.Fatal(err)
	}
	defer finish()
	cancel()
	if s.traceResult(op, context.Canceled) != context.Canceled {
		t.Fatal("request cancellation treated as shutdown")
	}
	shutdown()
	if s.traceResult(op, context.Canceled) != context.Canceled {
		t.Fatal("later shutdown masked caller cancellation")
	}
	for _, cause := range []error{context.DeadlineExceeded, errors.New("provider"), errors.Join(context.Canceled, errors.New("lease lost")),
		&rpc.CallError{Class: rpc.Canceled, Code: "RPC_IDENTITY_NO_HEALTHY_PROVIDER", Cause: context.Canceled},
		&rpc.CallError{Class: rpc.Canceled, Code: context.Canceled.Error(), Cause: errors.Join(context.Canceled, rpc.ErrRecordingFailed)},
	} {
		if s.traceResult(lifetime, cause) != cause {
			t.Fatal("shutdown masked", cause)
		}
	}
	if s.traceResult(t.Context(), context.Canceled) != context.Canceled {
		t.Fatal("uncancelled operation classified as shutdown")
	}
	deadline, stop := context.WithDeadline(t.Context(), time.Now().Add(-time.Second))
	defer stop()
	s.startup.lifetime = deadline
	s.closed.Store(true)
	if s.traceResult(lifetime, context.Canceled) != context.Canceled {
		t.Fatal("close masked lifetime timeout")
	}
}

func TestShutdownCancelsInFlightHeadAndRevokes(t *testing.T) {
	for _, mode := range []string{"lifetime", "close", "request"} {
		t.Run(mode, func(t *testing.T) {
			cfg := isolatedRPCConfig(t, false)
			gate := newIsolatedRPCGate(false)
			chain, _ := isolatedRPCChain(t, cfg.Config.Chains[0], 31406, "head", gate)
			cfg.Config.Chains = []config.Chain{chain}
			run := newIsolatedRPCRun(t, cfg, gate)
			var out bytes.Buffer
			s := run.s
			s.log.Close()
			s.log = observability.New(&out, "chain-parser-go", "owner", "r", "hash", config.Logging{Level: "info", Queue: 64, MaxBytes: 2048})
			if err := s.Start(run.ctx); err != nil {
				t.Fatal(err)
			}
			isolatedRPCHeight(t, s, chain.Key, 100)
			gate.armed.Store(true)
			request, cancel := context.WithCancel(run.ctx)
			defer cancel()
			if mode == "request" {
				s.ScheduleTick(request)
			} else {
				s.ScheduleTick(run.ctx)
			}
			isolatedRPCArrival(t, gate)
			switch mode {
			case "lifetime":
				run.cancel()
			case "request":
				cancel()
			case "close":
				s.Close()
			}
			isolatedRPCWait(t, gate.canceled, "head RPC still running")
			s.actor(chain.Key).mu.Lock()
			_, ready := s.stores[chain.Key].CurrentReference()
			s.actor(chain.Key).mu.Unlock()
			s.Close()
			if ready {
				t.Fatal("cancelled chain remained ready")
			}
			level, outcome, event, count := "info", "cancelled", "chain_sync_cancelled", uint64(0)
			if mode == "request" {
				level, outcome, event, count = "error", "error", "chain_sync_failed", 1
			}
			var traces, events int
			for _, line := range strings.Split(strings.TrimSpace(out.String()), "\n") {
				var row struct {
					Level, Event string
					Fields       map[string]any
				}
				if err := json.Unmarshal([]byte(line), &row); err != nil {
					t.Fatal(err)
				}
				if row.Event == "block_pipeline_trace" && row.Fields["stage"] == "head" {
					traces++
					if row.Level != level || row.Fields["outcome"] != outcome || row.Fields["trace_id"] == nil {
						t.Fatal(line)
					}
				}
				if row.Event == "chain_sync_cancelled" || row.Event == "chain_sync_failed" {
					events++
					if row.Event != event || row.Level != level {
						t.Fatal(line)
					}
				}
			}
			if traces != 1 || events != 1 || s.lastError.Load() != count {
				t.Fatal(s.lastError.Load(), out.String())
			}
		})
	}
}

func TestBlockPipelineTrace(t *testing.T) {
	var out bytes.Buffer
	cfg := &config.Snapshot{}
	cfg.Config.Logging = config.Logging{Level: "info", Queue: 16, MaxBytes: 2048}
	s := &Service{cfg: cfg, log: observability.New(&out, "chain-parser-go", "owner", "r", "hash", cfg.Config.Logging)}
	defer s.log.Close()
	const chain = "evm:1"
	var sampled, skipped domain.SnapshotRef
	for n := uint64(1); n <= 10000 && (sampled.JournalSeq == 0 || skipped.JournalSeq == 0); n++ {
		ref := domain.SnapshotRef{JournalSeq: n, Block: domain.BlockRef{ChainKey: chain, Number: n, Hash: fmt.Sprintf("0x%064x", n)}}
		id := sha256.Sum256([]byte(chain + "\n" + ref.Block.Hash))
		if binary.BigEndian.Uint64(id[:8])%100 == 0 {
			sampled = ref
		} else {
			skipped = ref
		}
	}
	if sampled.JournalSeq == 0 || skipped.JournalSeq == 0 {
		t.Fatal("missing sample fixtures")
	}
	start := time.Now()
	s.traceBlock(chain, "staged", start, skipped.Block, &skipped, false, nil)
	s.traceBlock(chain, "staged", start, sampled.Block, &sampled, false, nil)
	s.traceBlock(chain, "reorg", start, skipped.Block, &skipped, true, nil)
	s.traceBlock(chain, "sequential", start, skipped.Block, nil, false, errors.New("private-url"))
	s.traceBlock(chain, "reorg", start, domain.BlockRef{ChainKey: chain, Hash: "private-data"}, nil, true, errors.New("private-key"))
	s.traceBlock(chain, "reorg", start, skipped.Block, nil, true, errShutdownCancelled)
	s.log.Close()
	lines := strings.Split(strings.TrimSpace(out.String()), "\n")
	if len(lines) != 5 || strings.Contains(out.String(), "private") {
		t.Fatal("unexpected records", out.String())
	}
	for i, outcome := range []string{"success", "reorg", "error", "error", "cancelled"} {
		var record struct {
			Level  string
			Event  string
			Fields map[string]any
		}
		if err := json.Unmarshal([]byte(lines[i]), &record); err != nil {
			t.Fatal(err)
		}
		fields := record.Fields
		if record.Level != []string{"info", "warn", "error", "error", "warn"}[i] {
			t.Fatal(lines[i])
		}
		if outcome == "cancelled" && (fields["reason"] != "shutdown" || fields["reorg"] != true || fields["error_class"] != nil) {
			t.Fatal(lines[i])
		}
		if record.Event != "block_pipeline_trace" || fields["chain_key"] != chain || fields["outcome"] != outcome || fields["duration_us"] == nil || len(fmt.Sprint(fields["span_id"])) != 16 {
			t.Fatal(lines[i])
		}
		if i == 0 {
			id := sha256.Sum256([]byte(chain + "\n" + sampled.Block.Hash))
			if fields["trace_id"] != hex.EncodeToString(id[:16]) || fields["journal_seq"] != float64(sampled.JournalSeq) {
				t.Fatal(lines[i])
			}
		}
		if i >= 2 && fields["journal_seq"] != nil || i == 3 && (fields["block_hash"] != nil || fields["reorg"] != true) {
			t.Fatal(lines[i])
		}
	}
}
