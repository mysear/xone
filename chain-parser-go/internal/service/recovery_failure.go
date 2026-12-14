package service

import (
	"context"
	"errors"
	"strings"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

// Only one completed failure per chain. Never retain an error, RPC URL,
// response body or the pool's full dependency configuration in status.
type recoveryFailure struct {
	Code     string `json:"error_code"`
	PoolID   string `json:"pool_id,omitempty"`
	Protocol string `json:"protocol,omitempty"`
}

func (s *Service) observeRecoveryResult(chain string, err error, pool *config.PoolConfig) {
	stats := s.scopeTimings[chain]
	if stats == nil {
		return
	}
	var failure recoveryFailure
	if err != nil {
		failure.Code = recoveryCode(err, pool != nil)
		if pool != nil && !errors.Is(err, context.Canceled) &&
			(domain.ValidateEVMAddress(pool.ID) == nil || domain.ValidSingletonHistoryPoolID(pool.ID)) {
			if _, known := domain.Protocol(pool.Protocol); known {
				failure.PoolID, failure.Protocol = pool.ID, pool.Protocol
			}
		}
	}
	stats.mu.Lock()
	stats.lastFailure = failure
	stats.mu.Unlock()
}

func recoveryCode(err error, poolRead bool) string {
	// Match a closed set of local diagnostics. Provider errors, even typed
	// ones, must be reduced to known classes before returning them to users.
	switch code := err.Error(); code {
	case "BASELINE_ATTEMPT_BUDGET_EXCEEDED", "BASELINE_TOO_OLD", "BASELINE_FUTURE_TIMESTAMP",
		"LEASE_NOT_OWNED", "SCOPE_BUDGET", "SCOPE_FENCE_CHANGED", "SCOPE_ANCHOR_STALE",
		"NO_HEALTHY_PROVIDER", "ANCHOR_REORGED", "POOL_STATE_BLOCK_BINDING", "POOL_STATE_BUDGET",
		"POOL_TOKEN_IDENTITY", "PROTOCOL_UNSUPPORTED", "V2_CODE_HASH_MISMATCH", "V2_FACTORY_MISMATCH",
		"V2_ABI_SIZE", "V2_RESERVE_WIDTH", "V3_POOL_UNINITIALIZED":
		return code
	}
	switch class := rpc.Classify(err); class {
	case rpc.Canceled, rpc.Deadline, rpc.RecordingFailed, rpc.Transient, rpc.RateLimited,
		rpc.AccessDenied, rpc.IdentityMismatch, rpc.Unsupported, rpc.InvalidRequest,
		rpc.BudgetExceeded, rpc.Unavailable:
		return "RPC_" + strings.ToUpper(string(class))
	}
	if poolRead {
		return "POOL_STATE_READ_FAILED"
	}
	return "BASELINE_RECOVERY_FAILED"
}
