package service

import (
	"context"
	"fmt"
	"io"
	"slices"
	"strings"
	"sync"
	"time"
	"xone/chain-parser-go/internal/bootstrap"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

func (s *Service) writeCheckpointAgeMetrics(w io.Writer, nowMS uint64) {
	for chain := range s.stores {
		value, observed := s.checkpointBlockMS.Load(chain)
		if !observed {
			fmt.Fprintf(w, "xone_checkpoint_observed{chain=%q} 0\n", chain)
			continue
		}
		var ageMS uint64
		if blockMS := value.(uint64); nowMS > blockMS {
			ageMS = nowMS - blockMS
		}
		fmt.Fprintf(w, "xone_checkpoint_observed{chain=%q} 1\nxone_checkpoint_age_seconds{chain=%q} %d.%03d\n",
			chain, chain, ageMS/1000, ageMS%1000)
	}
}

// These are per-open online stores, independent of chain readiness. Snapshot
// each store before writing so a slow scrape cannot hold a reducer lock.
func (s *Service) writeStorageMetrics(w io.Writer) {
	for chain, store := range s.stores {
		if s.closed.Load() {
			return
		}
		m, ok := store.StorageMetrics()
		if !ok {
			continue
		}
		fmt.Fprintf(w, "xone_pebble_wal_written_bytes_total{chain=%q} %d\nxone_pebble_wal_disk_bytes{chain=%q} %d\nxone_pebble_disk_bytes{chain=%q} %d\n",
			chain, m.WALBytesWritten, chain, m.WALDiskBytes, chain, m.DiskBytes)
		fmt.Fprintf(w, "xone_pebble_flushes_total{chain=%q} %d\nxone_pebble_flushes_in_progress{chain=%q} %d\n",
			chain, m.FlushCount, chain, m.FlushInProgress)
		fmt.Fprintf(w, "xone_pebble_compactions_total{chain=%q} %d\nxone_pebble_compactions_in_progress{chain=%q} %d\n",
			chain, m.CompactionCount, chain, m.CompactionInProgress)
		fmt.Fprintf(w, "xone_pebble_compaction_seconds_total{chain=%q} %.9f\nxone_pebble_compaction_debt_bytes{chain=%q} %d\n",
			chain, m.CompactionDuration.Seconds(), chain, m.CompactionDebtBytes)
	}
}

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
	scopeHash                             string
	baseline                              scopeBaseline
	configured                            map[string]struct{}
	reachedTarget                         bool
	targetElapsed                         time.Duration
	websocket, subscribed                 bool
	subscriptionElapsed                   time.Duration
	liveBufferOverflows                   uint64
}

// Scope publication and the first qualified read share a generation. Later
// block commits advance the online clock without changing the baseline clock.
type scopeBaseline struct {
	source    string
	anchor    bootstrap.ScopeAnchor
	tailBytes uint64
}

func (b scopeBaseline) age(ref domain.SnapshotRef, now uint64) (uint64, bool) {
	if b.source == "" || b.anchor.TimestampMS == 0 || b.anchor.Cursor > ref.JournalSeq ||
		(b.anchor.Cursor == ref.JournalSeq && b.anchor.Hash != ref.Block.Hash) {
		return 0, false
	}
	return now - min(now, b.anchor.TimestampMS), true
}

func newScopeRestoreStats(chain config.Chain) *scopeRestoreStats {
	// Freeze the configured identities before startup priority selection,
	// deferrals and admitted catalog entries can change the attempted scope.
	stats := &scopeRestoreStats{configured: make(map[string]struct{}, len(chain.Pools)), websocket: chain.Websocket != nil}
	for _, pool := range chain.Pools {
		stats.configured[pool.ID] = struct{}{}
	}
	return stats
}

func (stats *scopeRestoreStats) coversTarget(pools []domain.Pool) bool {
	if len(stats.configured) == 0 || len(pools) < len(stats.configured) {
		return false
	}
	// Published snapshots have already rejected duplicate pool IDs.
	matched := 0
	for _, pool := range pools {
		if _, ok := stats.configured[pool.PoolID]; ok {
			matched++
		}
	}
	return matched == len(stats.configured)
}

// Read the local serving barrier (including authority expiry) and the same
// per-chain freshness limit as online reads. Scrapes never renew a lease,
// fetch a head, or clone the snapshot. Owner authorization stays on the API.
func (s *Service) localScopeSample(chain string) (domain.SnapshotRef, uint64) {
	store := s.stores[chain]
	if store == nil || s.closed.Load() {
		return domain.SnapshotRef{}, 0
	}
	ref, ready := store.CurrentReference()
	now := uint64(time.Now().UnixMilli())
	if !ready || bootstrap.CheckTimestampMS(ref.Block.TimestampMS, now, s.cfg.Config.MaxBaselineAgeMS(chain)) != nil {
		return domain.SnapshotRef{}, 0
	}
	return ref, now
}

func (stats *scopeRestoreStats) activePools(ref domain.SnapshotRef) int {
	if !stats.firstQualified || ref.OnlineGeneration == 0 || ref.OnlineGeneration != stats.generation || ref.ScopeHash != stats.scopeHash {
		return 0
	}
	return stats.lastPools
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
func (s *Service) observeQualifiedScope(snapshot domain.Snapshot, baseline scopeBaseline, deferred ...recoveryFailure) {
	if len(snapshot.Pools) == 0 {
		return
	}
	stats := s.scopeTimings[snapshot.Reference.Block.ChainKey]
	if stats == nil {
		return
	}
	elapsed := time.Since(s.constructedAt)
	stats.mu.Lock()
	defer stats.mu.Unlock()
	if !stats.firstQualified {
		stats.firstQualified = true
		stats.firstElapsed = elapsed
	}
	if !stats.reachedTarget && stats.coversTarget(snapshot.Pools) {
		stats.reachedTarget = true
		stats.targetElapsed = elapsed
	}
	stats.scopeHash = snapshot.Reference.ScopeHash
	stats.baseline = baseline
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
	ref, now := s.localScopeSample(chain)
	stats.mu.Lock()
	defer stats.mu.Unlock()
	status := map[string]any{"observed": stats.firstQualified, "restore_attempts": stats.attempts, "restore_successes": stats.success, "restore_failures": stats.failures, "old_write_rejections": stats.rejected, "last_restore_ms": stats.lastElapsed.Milliseconds(), "target_scope_pool_count": stats.targetPools, "last_qualified_pool_count": stats.lastPools, "online_generation": stats.generation, "history_blocks_readiness": false}
	status["expired_tail_reanchor_attempts"] = stats.expiredTailReanchors
	status["configured_scope_pool_count"] = len(stats.configured)
	active := stats.activePools(ref)
	status["active_scope_pool_count"] = active
	if active > 0 {
		status["online_state_age_ms"] = now - min(now, ref.Block.TimestampMS)
		if age, ok := stats.baseline.age(ref, now); ok {
			status["baseline_source"] = stats.baseline.source
			status["baseline_age_ms"] = age
			status["bounded_tail_bytes"] = stats.baseline.tailBytes
		}
	}
	if stats.reachedTarget {
		status["startup_to_target_scope_ready_ms"] = stats.targetElapsed.Milliseconds()
	}
	if stats.websocket {
		status["live_buffer_overflows"] = stats.liveBufferOverflows
	}
	if stats.subscribed {
		status["startup_to_live_subscription_ms"] = stats.subscriptionElapsed.Milliseconds()
	}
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
func (s *Service) writeRecoveryMetrics(output io.Writer) {
	for chain, stats := range s.scopeTimings {
		ref, now := s.localScopeSample(chain)
		// A slow scrape must not stall publication or the WS hint consumer.
		w := &strings.Builder{}
		stats.mu.Lock()
		active := stats.activePools(ref)
		fmt.Fprintf(w, "xone_configured_scope_pool_count{chain=%q} %d\nxone_active_scope_pool_count{chain=%q} %d\n", chain, len(stats.configured), chain, active)
		if active > 0 {
			age := now - min(now, ref.Block.TimestampMS)
			fmt.Fprintf(w, "xone_online_generation{chain=%q} %d\nxone_online_state_age_seconds{chain=%q} %.3f\n", chain, ref.OnlineGeneration, chain, float64(age)/1000)
			if baselineAge, ok := stats.baseline.age(ref, now); ok {
				fmt.Fprintf(w, "xone_baseline_source_info{chain=%q,source=%q} 1\nxone_baseline_age_seconds{chain=%q} %.3f\nxone_bounded_tail_bytes{chain=%q} %d\n",
					chain, stats.baseline.source, chain, float64(baselineAge)/1000, chain, stats.baseline.tailBytes)
			}
		}
		if stats.reachedTarget {
			fmt.Fprintf(w, "xone_startup_to_target_scope_ready_seconds{chain=%q} %.9f\n", chain, stats.targetElapsed.Seconds())
		}
		if stats.websocket {
			fmt.Fprintf(w, "xone_live_buffer_overflow_total{chain=%q} %d\n", chain, stats.liveBufferOverflows)
		}
		if stats.subscribed {
			fmt.Fprintf(w, "xone_startup_to_live_subscription_seconds{chain=%q} %.9f\n", chain, stats.subscriptionElapsed.Seconds())
		}
		fmt.Fprintf(w, "xone_expired_tail_reanchor_attempts_total{chain=%q} %d\n", chain, stats.expiredTailReanchors)
		fmt.Fprintf(w, "xone_scope_restore_attempts_total{chain=%q} %d\nxone_scope_restore_success_total{chain=%q} %d\nxone_scope_restore_failures_total{chain=%q} %d\nxone_old_scope_write_rejected_total{chain=%q} %d\nxone_target_scope_pool_count{chain=%q} %d\nxone_last_scope_restore_seconds{chain=%q} %.9f\n", chain, stats.attempts, chain, stats.success, chain, stats.failures, chain, stats.rejected, chain, stats.targetPools, chain, stats.lastElapsed.Seconds())
		if stats.firstQualified {
			fmt.Fprintf(w, "xone_first_qualified_snapshot_seconds{chain=%q} %.9f\n", chain, stats.firstElapsed.Seconds())
		}
		stats.mu.Unlock()
		_, _ = io.WriteString(output, w.String())
	}
}
