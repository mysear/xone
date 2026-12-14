package service

import (
	"context"
	"errors"
	"slices"
	"testing"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/control"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

func TestInitialDeferralBoundedSelection(t *testing.T) {
	a := config.PoolConfig{ID: "0x0000000000000000000000000000000000000001", Protocol: "uniswap-v2"}
	b, c := a, a
	b.ID = "0x0000000000000000000000000000000000000002"
	c.ID = "0x0000000000000000000000000000000000000003"
	selected := []config.PoolConfig{a, b, c}
	transient := errors.New("RPC_HTTP_503")
	d := initialDeferrals{limit: 1}
	d.exclude(selected, 1, transient)
	want := recoveryFailure{Code: "RPC_TRANSIENT", PoolID: b.ID, Protocol: b.Protocol}
	if !slices.Equal(d.next, []string{a.ID, c.ID}) || !slices.Equal(d.deferred, []recoveryFailure{want}) || selected[1].ID != b.ID {
		t.Fatalf("unexpected reduced selection: %+v", d)
	}
	d.next = nil
	d.exclude([]config.PoolConfig{a, c}, 0, transient)
	if d.next != nil || len(d.deferred) != 1 {
		t.Fatal("exceeded deferral limit")
	}
	d.limit = 2
	d.exclude([]config.PoolConfig{a, c}, 0, transient)
	if !slices.Equal(d.next, []string{c.ID}) || len(d.deferred) != 2 {
		t.Fatal("did not shrink the same batch")
	}
	d.limit = 3
	d.next = nil
	d.exclude([]config.PoolConfig{c}, 0, transient)
	if d.next != nil || len(d.deferred) != 2 {
		t.Fatal("excluded final pool")
	}
}

func TestInitialDeferralRejectsGlobalFailures(t *testing.T) {
	p := config.PoolConfig{ID: "0x0000000000000000000000000000000000000001", Protocol: "uniswap-v2"}
	for _, err := range []error{
		context.Canceled, context.DeadlineExceeded, errBaselineAttemptBudget,
		errors.New("RPC_WRONG_CHAIN"), errors.New("POOL_STATE_BLOCK_BINDING"),
		errors.New("ANCHOR_REORGED"), errors.New("RPC_RATE_BUDGET"), errors.New("RPC_HTTP_429"),
		errors.New("V2_CODE_HASH_MISMATCH"), errors.New("V3_POOL_UNINITIALIZED"),
		errors.New("RPC_PROOF_WINDOW_UNAVAILABLE"),
		errors.New("RPC_NETWORK"), errors.New("arbitrary provider response"),
		&rpc.CallError{Class: rpc.Transient, Code: "RPC_HTTP_503", Cause: rpc.ErrRecordingFailed},
		&rpc.CallError{Class: rpc.Transient, Code: "RPC_HTTP_503", Cause: context.Canceled},
	} {
		d := initialDeferrals{limit: 1}
		d.exclude([]config.PoolConfig{p, {}}, 0, err)
		if d.next != nil || d.deferred != nil {
			t.Fatalf("deferred on %v", err)
		}
	}
}

func TestInitialDeferralRejectsWriterHistory(t *testing.T) {
	if hasInitialScopeFloor(nil) || hasInitialScopeFloor(&writerSession{takeover: true}) {
		t.Fatal("new lease rejected")
	}
	for _, w := range []*writerSession{
		{floor: domain.SnapshotRef{JournalSeq: 3}},
		{lease: control.Lease{Generation: 1}},
		{lease: control.Lease{JournalSeq: 1}},
		{expiredFloor: &control.JournalRecoveryFloor{}},
		{reorgUnresolved: "ONLINE_SCOPE_REVOKED"},
	} {
		if !hasInitialScopeFloor(w) {
			t.Fatal("existing writer history ignored")
		}
	}
}
