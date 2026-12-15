package service

import (
	"bytes"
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
)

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
	s.log.Close()
	lines := strings.Split(strings.TrimSpace(out.String()), "\n")
	if len(lines) != 4 || strings.Contains(out.String(), "private") {
		t.Fatal("unexpected records", out.String())
	}
	for i, outcome := range []string{"success", "reorg", "error", "error"} {
		var record struct {
			Event  string
			Fields map[string]any
		}
		if err := json.Unmarshal([]byte(lines[i]), &record); err != nil {
			t.Fatal(err)
		}
		fields := record.Fields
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
