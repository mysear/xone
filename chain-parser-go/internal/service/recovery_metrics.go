package service

import (
	"context"
	"fmt"
	"io"
	"slices"
	"strings"
	"sync"
	"time"
	"xone/chain-parser-go/internal/domain"
)

func (s *Service) writeHistoryMetrics(ctx context.Context, w io.Writer) {
	s.historyMu.Lock()
	runtimes := make(map[string]*HistoryRuntime, len(s.historyRuntime))
	for chain, runtime := range s.historyRuntime {
		runtimes[chain] = runtime
	}
	s.historyMu.Unlock()
	for chain, runtime := range runtimes {
		status, err := runtime.SourceStatus(ctx)
		if err != nil {
			continue
		}
		fmt.Fprintf(w, "xone_history_queue_jobs{chain=%q} %d\nxone_history_queue_job_limit{chain=%q} %d\nxone_history_retained_bytes{chain=%q} %d\nxone_history_retained_byte_limit{chain=%q} %d\n",
			chain, status.Queue.ActiveJobs, chain, status.Queue.MaxJobs, chain, status.Queue.Bytes, chain, status.Queue.MaxBytes)
		fmt.Fprintf(w, "xone_history_retained_job_records{chain=%q} %d\nxone_history_retained_job_record_limit{chain=%q} %d\n",
			chain, len(status.Queue.Jobs), chain, status.Queue.RetainedJobLimit)
		fmt.Fprintf(w, "xone_history_completed_blocks_total{chain=%q} %d\n", chain, status.CompletedBlocks)
		if !status.LastCompletedAt.IsZero() {
			fmt.Fprintf(w, "xone_history_last_completed_timestamp_seconds{chain=%q} %d\n", chain, status.LastCompletedAt.Unix())
		}
		if status.Queue.ScopeStale {
			continue
		}
		pending := 0
		if status.Queue.PendingBaseline != nil {
			pending = 1
		}
		fmt.Fprintf(w, "xone_history_gap_range_count{chain=%q} %d\nxone_history_lag_blocks{chain=%q} %d\nxone_history_baseline_registration_pending{chain=%q} %d\n", chain, len(status.Queue.Gaps), chain, status.Queue.LagBlocks, chain, pending)
		fmt.Fprintf(w, "xone_history_backlog_blocks{chain=%q} %d\nxone_history_unqueued_blocks{chain=%q} %d\n",
			chain, status.Queue.BacklogBlocks, chain, status.Queue.UnqueuedBlocks)
		fmt.Fprintf(w, "xone_history_deferred_jobs{chain=%q} %d\nxone_history_deferred_blocks{chain=%q} %d\n",
			chain, status.Queue.DeferredJobs, chain, status.Queue.DeferredBlocks)
		if status.RepairETASeconds != nil {
			fmt.Fprintf(w, "xone_history_repair_eta_seconds{chain=%q} %.3f\n", chain, *status.RepairETASeconds)
		}
	}
}

type scopeRestoreStats struct {
	mu                                    sync.Mutex
	attempts, success, failures, rejected uint64
	expiredTailReanchors                  uint64
	lastFailure                           recoveryFailure
	initialDeferred                       []recoveryFailure
	firstQualified                        bool
	firstElapsed, lastElapsed             time.Duration
	targetPools, lastPools                int
	generation                            uint64
}

func (s *Service) observeExpiredTail(chain string) {
	if stats := s.scopeTimings[chain]; stats != nil {
		stats.mu.Lock()
		stats.expiredTailReanchors++
		stats.mu.Unlock()
	}
}

func (s *Service) startScopeMetrics(chain string) func(error) {
	stats := s.scopeTimings[chain]
	if stats == nil {
		return func(error) {}
	}
	start := time.Now()
	stats.mu.Lock()
	stats.attempts++
	stats.mu.Unlock()
	return func(err error) {
		stats.mu.Lock()
		defer stats.mu.Unlock()
		stats.lastElapsed = time.Since(start)
		if err == nil {
			stats.success++
		} else {
			stats.failures++
			message := err.Error()
			if strings.Contains(message, "FENCED") || strings.Contains(message, "FENCE_CHANGED") || strings.Contains(message, "SCOPE_OWNER_LEDGER_CHANGED") {
				stats.rejected++
			}
		}
	}
}
func (s *Service) setScopeTarget(chain string, count int) {
	if stats := s.scopeTimings[chain]; stats != nil {
		stats.mu.Lock()
		stats.targetPools = count
		stats.mu.Unlock()
	}
}
func (s *Service) observeQualifiedScope(snapshot domain.Snapshot, deferred ...recoveryFailure) {
	if len(snapshot.Pools) == 0 {
		return
	}
	stats := s.scopeTimings[snapshot.Reference.Block.ChainKey]
	if stats == nil {
		return
	}
	stats.mu.Lock()
	defer stats.mu.Unlock()
	if !stats.firstQualified {
		stats.firstQualified = true
		stats.firstElapsed = time.Since(s.constructedAt)
	}
	stats.lastPools = len(snapshot.Pools)
	stats.initialDeferred = append(stats.initialDeferred, deferred...)
	stats.initialDeferred = slices.DeleteFunc(stats.initialDeferred, func(f recoveryFailure) bool {
		return slices.ContainsFunc(snapshot.Pools, func(p domain.Pool) bool { return p.PoolID == f.PoolID })
	})
	if stats.targetPools == 0 {
		stats.targetPools = len(snapshot.Pools)
	}
	stats.generation = snapshot.Reference.OnlineGeneration
}
func (s *Service) scopeRecoveryStatus(chain string) map[string]any {
	stats := s.scopeTimings[chain]
	if stats == nil {
		return map[string]any{"observed": false}
	}
	stats.mu.Lock()
	defer stats.mu.Unlock()
	status := map[string]any{"observed": stats.firstQualified, "restore_attempts": stats.attempts, "restore_successes": stats.success, "restore_failures": stats.failures, "old_write_rejections": stats.rejected, "last_restore_ms": stats.lastElapsed.Milliseconds(), "target_scope_pool_count": stats.targetPools, "last_qualified_pool_count": stats.lastPools, "online_generation": stats.generation, "history_blocks_readiness": false}
	status["expired_tail_reanchor_attempts"] = stats.expiredTailReanchors
	if stats.lastFailure.Code != "" {
		status["last_failure"] = stats.lastFailure
	}
	if len(stats.initialDeferred) > 0 {
		status["initial_deferred_pools"] = slices.Clone(stats.initialDeferred)
	}
	if stats.firstQualified {
		status["first_qualified_snapshot_ms"] = stats.firstElapsed.Milliseconds()
	}
	return status
}
func (s *Service) writeRecoveryMetrics(w io.Writer) {
	for chain, stats := range s.scopeTimings {
		stats.mu.Lock()
		fmt.Fprintf(w, "xone_expired_tail_reanchor_attempts_total{chain=%q} %d\n", chain, stats.expiredTailReanchors)
		fmt.Fprintf(w, "xone_scope_restore_attempts_total{chain=%q} %d\nxone_scope_restore_success_total{chain=%q} %d\nxone_scope_restore_failures_total{chain=%q} %d\nxone_old_scope_write_rejected_total{chain=%q} %d\nxone_target_scope_pool_count{chain=%q} %d\nxone_last_scope_restore_seconds{chain=%q} %.9f\n", chain, stats.attempts, chain, stats.success, chain, stats.failures, chain, stats.rejected, chain, stats.targetPools, chain, stats.lastElapsed.Seconds())
		if stats.firstQualified {
			fmt.Fprintf(w, "xone_first_qualified_snapshot_seconds{chain=%q} %.9f\n", chain, stats.firstElapsed.Seconds())
		}
		stats.mu.Unlock()
	}
}
