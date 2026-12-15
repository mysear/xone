package service

import (
	"context"
	"crypto/sha256"
	"encoding/binary"
	"encoding/hex"
	"errors"
	"fmt"
	"strings"
	"time"

	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/rpc"
)

var errShutdownCancelled = errors.New("SERVICE_SHUTDOWN_CANCELLED")

// Only classify bare cancellation or its exact RPC envelope at shutdown.
// An individual request, deadline, joined failure or startup rollback must
// still be reported as an error. Never replace the error returned to callers.
func (s *Service) traceResult(ctx context.Context, err error) error {
	call, rpcError := err.(*rpc.CallError)
	if err != context.Canceled && !(rpcError && call.Class == rpc.Canceled && call.Cause == context.Canceled && call.Code == context.Canceled.Error()) {
		return err
	}
	if ctx.Err() != context.Canceled {
		return err
	}
	if caller, ok := ctx.Value(independentCaller{}).(context.Context); ok && caller.Err() != nil {
		return err
	}
	s.lifecycleMu.Lock()
	defer s.lifecycleMu.Unlock()
	if s.startup != nil && s.startup.lifetime.Err() != nil {
		if s.startup.lifetime.Err() == context.Canceled {
			return errShutdownCancelled
		}
		return err
	}
	if s.closed.Load() {
		return errShutdownCancelled
	}
	return err
}

// Sample by block identity so duplicate observations and retries agree.
// Only published references can supply snapshot fields. In particular a
// failed source read must not attach the previously published block as its own.
func (s *Service) traceBlock(chain, stage string, start time.Time, block domain.BlockRef, published *domain.SnapshotRef, reorg bool, err error) {
	if s.log == nil {
		return
	}
	if published != nil {
		block = published.Block
	}
	known := block.ChainKey == chain && len(block.Hash) == 66 && strings.HasPrefix(block.Hash, "0x")
	if known {
		var digest [32]byte
		_, invalid := hex.Decode(digest[:], []byte(block.Hash[2:]))
		known = invalid == nil
	}
	var id [32]byte
	if known {
		id = sha256.Sum256([]byte(chain + "\n" + block.Hash))
	} else {
		id = sha256.Sum256([]byte(fmt.Sprintf("%s\n%s\n%d", chain, stage, start.UnixNano())))
	}
	if err == nil && !reorg && binary.BigEndian.Uint64(id[:8])%s.cfg.Config.Logging.TraceInterval() != 0 {
		return
	}
	span := sha256.Sum256([]byte(fmt.Sprintf("%x\n%s\n%d", id, stage, start.UnixNano())))
	fields := map[string]any{
		"trace_id": hex.EncodeToString(id[:16]), "span_id": hex.EncodeToString(span[:8]),
		"chain_key": chain, "stage": stage, "duration_us": time.Since(start).Microseconds(),
		"outcome": "success",
	}
	if known {
		fields["block_hash"] = block.Hash
		fields["block_number"] = block.Number
	} else if block.ChainKey == chain && block.Number > 0 {
		fields["block_number"] = block.Number
	}
	if published != nil {
		fields["writer_epoch"] = published.WriterEpoch
		fields["canonical_epoch"] = published.CanonicalEpoch
		fields["online_generation"] = published.OnlineGeneration
		fields["journal_seq"] = published.JournalSeq
	}
	level := "info"
	if reorg {
		level, fields["outcome"], fields["reorg"] = "warn", "reorg", true
	}
	if err == errShutdownCancelled {
		fields["outcome"], fields["reason"] = "cancelled", "shutdown"
	} else if err != nil {
		level, fields["outcome"] = "error", "error"
		// Provider errors can contain raw URLs, addresses and request data.
		var staged *ingest.StageError
		switch {
		case errors.Is(err, context.Canceled):
			fields["error_class"] = "cancelled"
		case errors.Is(err, context.DeadlineExceeded):
			fields["error_class"] = "timeout"
		case errors.As(err, &staged):
			fields["error_class"] = "staging"
		default:
			fields["error_class"] = "pipeline"
		}
	}
	s.log.Event(level, "block_pipeline_trace", fields)
}
