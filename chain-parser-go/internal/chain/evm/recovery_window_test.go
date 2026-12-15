package evm

import (
	"context"
	"errors"
	"strings"
	"testing"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

func TestRecoveryWindowReadsIntermediateNativeReceiptsOnly(t *testing.T) {
	f := newNormalNativeFixture(t, "optimism-regolith")
	a := f.adapter(t)
	middle, err := blockReference(a.Chain.Key, f.target)
	if err != nil {
		t.Fatal(err)
	}
	base := domain.BlockRef{ChainKey: middle.ChainKey, Number: middle.Number - 1, Hash: middle.ParentHash, TimestampMS: middle.TimestampMS - 1000}
	parent := domain.Snapshot{Reference: domain.SnapshotRef{Block: base}}
	head := domain.BlockRef{ChainKey: middle.ChainKey, Number: middle.Number + 1, Hash: "0x" + strings.Repeat("a", 64), ParentHash: middle.Hash, TimestampMS: middle.TimestampMS + 1000}
	tail := map[uint64]domain.BlockRef{middle.Number: middle, head.Number: head}
	ctx := context.WithValue(context.Background(), nativeDutyKey{}, "owner-recovery")
	used, err := a.VerifyRecoveryWindow(ctx, parent, head, nil, []Receipt{}, tail, 1<<24)
	if err != nil || used == 0 || f.receiptReads.Load() == 0 || f.stateReads.Load() != 0 {
		t.Fatalf("intermediate receipt verification used %d bytes, reads %d, state reads %d, err = %v", used, f.receiptReads.Load(), f.stateReads.Load(), err)
	}
}

func TestRecoveryWindowReusesTerminalReceiptsAndChecksQuietTransition(t *testing.T) {
	// No RPC client. An adjacent block must use the already qualified receipts.
	a := Adapter{Chain: config.Chain{Key: "evm:1", BlockIntegrity: ChainNativeCommitmentsV2}}
	pool := domain.Pool{PoolID: "pair", Protocol: domain.V2CompleteProtocol, Reserve0: "100", Reserve1: "200",
		V2: &domain.V2State{Swap: &domain.V2SwapState{RawBalance0: "100", RawBalance1: "200",
			BlockTimestampLast: 10, Price0CumulativeLast: "30", Price1CumulativeLast: "40"}}}
	base := domain.BlockRef{ChainKey: a.Chain.Key, Number: 5, Hash: "parent", TimestampMS: 1000}
	parent := domain.Snapshot{Reference: domain.SnapshotRef{Block: base}, Pools: []domain.Pool{pool}}
	head := domain.BlockRef{ChainKey: a.Chain.Key, Number: 6, Hash: "head", ParentHash: base.Hash, TimestampMS: 2000}
	verify := func(limit uint64) (uint64, error) {
		return a.VerifyRecoveryWindow(context.Background(), parent, head, []domain.Pool{pool}, []Receipt{}, map[uint64]domain.BlockRef{head.Number: head}, limit)
	}
	used, err := verify(1 << 20)
	if err != nil || used == 0 {
		t.Fatalf("adjacent block used %d bytes, err = %v", used, err)
	}
	if _, err := verify(used - 1); !errors.Is(err, ErrCommittedReceiptLimit) {
		t.Fatalf("byte budget error = %v", err)
	}
	pool.Reserve0 = "101"
	if _, err := verify(used); err == nil || err.Error() != "V2_COMPLETE_RESERVES_CHANGED_WITHOUT_SYNC" {
		t.Fatalf("quiet transition error = %v", err)
	}
	head.ParentHash = "other"
	if _, err := verify(used); !errors.Is(err, ErrCommittedReceiptAnchor) {
		t.Fatalf("discontinuity error = %v", err)
	}
}
