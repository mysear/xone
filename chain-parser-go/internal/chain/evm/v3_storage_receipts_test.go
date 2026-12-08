package evm

import (
	"testing"

	"xone/chain-parser-go/internal/domain"
)

func TestNativePancakeFeeReceiptsReplayAcrossBlocks(t *testing.T) {
	const beforeRate = 3200 | 3400<<16
	const afterRate = 2000 << 16
	pool := func(left, right domain.Amount, rate uint32) domain.Pool {
		return domain.Pool{PoolID: "pool", Protocol: "pancake-v3", V3: &domain.V3State{
			FeeProtocol: rate,
			SwapFees:    &domain.V3SwapFeeState{ProtocolFees0: left, ProtocolFees1: right},
		}}
	}
	witness := func(events ...domain.NativeV3ReceiptEvent) domain.FactBlock {
		for i := range events {
			events[i].PoolID = "pool"
			events[i].LogIndex = uint64(i)
		}
		return domain.FactBlock{NativeV3: &domain.NativeV3ReceiptWitness{
			Pools: map[string]domain.NativeV3ReceiptScope{"pool": {PancakeFees: true}}, Events: events,
		}}
	}
	blocks := []domain.FactBlock{
		witness(
			domain.NativeV3ReceiptEvent{Kind: "flash", Amount0: "100", Amount1: "100"},
			domain.NativeV3ReceiptEvent{Kind: "swap", Amount0: "0", Amount1: "6"},
			domain.NativeV3ReceiptEvent{Kind: "rate", OldSetting: beforeRate, NewSetting: afterRate},
		),
		witness(
			domain.NativeV3ReceiptEvent{Kind: "collect", Amount0: "7", Amount1: "5"},
			domain.NativeV3ReceiptEvent{Kind: "flash", Amount0: "0", Amount1: "25"},
		),
	}
	parent := []domain.Pool{pool("340282366920938463463374607431768211454", "10", beforeRate)}
	child := []domain.Pool{pool("23", "50", afterRate)}
	if err := verifyNativePancakeV3FeeReceipts(parent, child, blocks); err != nil {
		t.Fatal(err)
	}
	child[0].V3.SwapFees.ProtocolFees1 = "49"
	if err := verifyNativePancakeV3FeeReceipts(parent, child, blocks); err == nil || err.Error() != "PANCAKE_V3_RECEIPT_FEE_LEDGER_MISMATCH" {
		t.Fatalf("unexpected fee mismatch result: %v", err)
	}
	blocks[0].NativeV3 = nil
	if err := verifyNativePancakeV3FeeReceipts(parent, child, blocks); err != nil {
		t.Fatalf("legacy window must not invent receipt coverage: %v", err)
	}
}
