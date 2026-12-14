package service

import (
	"context"
	"errors"
	"strings"
	"testing"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/rpc"
)

func TestRecoveryFailureOnlyReportsBoundedLocalEvidence(t *testing.T) {
	const chain = "evm:1"
	s := &Service{scopeTimings: map[string]*scopeRestoreStats{chain: {}, "evm:10": {}}}
	pool := config.PoolConfig{ID: "0x" + strings.Repeat("12", 20), Protocol: "uniswap-v2"}
	const secret = "https://private.invalid/raw?key=secret"
	untrusted := &rpc.CallError{Class: rpc.ErrorClass(secret), Code: secret, ProviderID: secret}
	s.observeRecoveryResult(chain, untrusted, &pool)
	first := s.scopeRecoveryStatus(chain)
	want := recoveryFailure{Code: "POOL_STATE_READ_FAILED", PoolID: pool.ID, Protocol: pool.Protocol}
	if first["last_failure"] != want || s.scopeRecoveryStatus("evm:10")["last_failure"] != nil {
		t.Fatal("raw failure data leaked or crossed chains")
	}
	for _, test := range []struct {
		err  error
		pool *config.PoolConfig
		code string
	}{
		{errors.New(secret), nil, "BASELINE_RECOVERY_FAILED"},
		{context.Canceled, &pool, "RPC_CANCELED"},
		{errors.New("POOL_STATE_BUDGET"), &config.PoolConfig{ID: secret, Protocol: pool.Protocol}, "POOL_STATE_BUDGET"},
		{errBaselineAttemptBudget, &config.PoolConfig{ID: pool.ID, Protocol: secret}, "BASELINE_ATTEMPT_BUDGET_EXCEEDED"},
		{rpc.ErrRecordingFailed, nil, "RPC_RECORDING_FAILED"},
	} {
		s.observeRecoveryResult(chain, test.err, test.pool)
		if s.scopeRecoveryStatus(chain)["last_failure"] != (recoveryFailure{Code: test.code}) {
			t.Fatalf("invalid pool attribution or unsafe diagnostic for %s", test.code)
		}
	}
	s.observeRecoveryResult(chain, nil, nil)
	if _, present := s.scopeRecoveryStatus(chain)["last_failure"]; present || first["last_failure"] != want {
		t.Fatal("success did not clear status or mutated a previous report")
	}
}
