package evm

import (
	"context"
	"errors"
	"fmt"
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
	pair := "0x" + strings.Repeat("ab", 20)
	a.Chain.Pools = []config.PoolConfig{{ID: pair, Protocol: "uniswap-v2"}}
	pool := domain.Pool{PoolID: pair, Protocol: "uniswap-v2", Reserve0: "100", Reserve1: "200"}
	parent := domain.Snapshot{Reference: domain.SnapshotRef{Block: base}, Pools: []domain.Pool{pool}}
	head := domain.BlockRef{ChainKey: middle.ChainKey, Number: middle.Number + 1, Hash: "0x" + strings.Repeat("a", 64), ParentHash: middle.Hash, TimestampMS: middle.TimestampMS + 1000}
	tail := map[uint64]domain.BlockRef{middle.Number: middle, head.Number: head}
	ctx := context.WithValue(context.Background(), nativeDutyKey{}, "owner-recovery")
	pool.Reserve0 = "101"
	terminal := []Receipt{{Logs: []Log{{BlockHash: head.Hash, Address: pair, Topics: []string{v2SyncTopic},
		TxIndex: "0x0", Index: "0x0", Data: fmt.Sprintf("0x%064x%064x", 101, 200)}}}}
	window, err := a.VerifyRecoveryWindow(ctx, parent, head, []domain.Pool{pool}, terminal, tail, 1<<24)
	if err != nil || window.Bytes == 0 || f.receiptReads.Load() == 0 || f.stateReads.Load() != 0 {
		t.Fatalf("intermediate receipt verification reads %d, state reads %d, err = %v", f.receiptReads.Load(), f.stateReads.Load(), err)
	}
	if len(window.Blocks) != 2 || window.Blocks[0].Block != middle || window.Blocks[1].Block != head ||
		len(window.Blocks[1].Liquidity) != 1 || window.Blocks[1].Liquidity[0].Amount0 != "101" ||
		!strings.Contains(window.DecoderVersion, domain.PairLiquidityDecoderSuffix) {
		t.Fatalf("recovery lost decoded boundaries: %+v", window)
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
	verify := func(limit uint64) (*RecoveryWindow, error) {
		return a.VerifyRecoveryWindow(context.Background(), parent, head, []domain.Pool{pool}, []Receipt{}, map[uint64]domain.BlockRef{head.Number: head}, limit)
	}
	window, err := verify(1 << 20)
	if err != nil || window.Bytes == 0 {
		t.Fatalf("adjacent block window = %+v, err = %v", window, err)
	}
	used := window.Bytes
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

func TestRecoveryTridentSyncUsesBlockOrderBeforeLogIndex(t *testing.T) {
	sync := func(index uint64, reserve domain.Amount) domain.FactBlock {
		return domain.FactBlock{Liquidity: []domain.LiquidityFact{{
			PoolID: "pair", LogIndex: index, Kind: "SYNC", Amount0: reserve, Amount1: "200", AmountUnit: domain.BentoBoxShareAmountUnit,
		}}}
	}
	blocks := []domain.FactBlock{sync(99, "100"), sync(1, "101"), {}}
	state := &domain.TridentState{}
	state.Tokens[0].ReserveShares, state.Tokens[1].ReserveShares = "101", "200"
	pools := []domain.Pool{{PoolID: "pair", TridentConstantProduct: state}}
	if err := verifyTridentReserveEvents(blocks, pools); err != nil {
		t.Fatal(err)
	}
	state.Tokens[0].ReserveShares = "100"
	if err := verifyTridentReserveEvents(blocks, pools); err == nil || err.Error() != "TRIDENT_SYNC_RESERVE_MISMATCH" {
		t.Fatalf("accepted stale shares: %v", err)
	}
}
