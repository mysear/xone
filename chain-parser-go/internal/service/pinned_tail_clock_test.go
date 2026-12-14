package service

import (
	"context"
	"testing"

	"xone/chain-parser-go/internal/domain"
)

func TestExpiredPinnedTailRequiresStaleIntermediateChild(t *testing.T) {
	base := domain.BlockRef{ChainKey: "evm:1", Number: 11, Hash: "a", TimestampMS: 1000}
	first := domain.BlockRef{ChainKey: base.ChainKey, Number: 12, Hash: "b", ParentHash: "a", TimestampMS: 2000}
	head := domain.BlockRef{ChainKey: base.ChainKey, Number: 13, Hash: "c", ParentHash: "b", TimestampMS: 3000}
	if !expiredPinnedTail(base, head, first, 3001, 1000) {
		t.Fatal("expired child not detected")
	}
	if expiredPinnedTail(base, head, first, 3000, 1000) || expiredPinnedTail(base, first, first, 3001, 1000) {
		t.Fatal("inclusive age limit or single-step tail caused reanchor")
	}
	for _, change := range []func(*domain.BlockRef){
		func(b *domain.BlockRef) { b.ChainKey = "evm:56" },
		func(b *domain.BlockRef) { b.Hash = "" },
		func(b *domain.BlockRef) { b.ParentHash = "other" },
		func(b *domain.BlockRef) { b.Number++ },
		func(b *domain.BlockRef) { b.TimestampMS = base.TimestampMS - 1 },
		func(b *domain.BlockRef) { b.TimestampMS = 40000 },
	} {
		child := first
		change(&child)
		if expiredPinnedTail(base, head, child, 3001, 1000) {
			t.Fatalf("invalid child triggered reanchor: %+v", child)
		}
	}
}

func TestBeaconTailKeepsOnlyAdmittedFirstClock(t *testing.T) {
	view, head, base, refs := retainedBeaconTail(t, 3)
	head.TimestampMS = 4000
	for i := uint64(1); i <= 2; i++ {
		b := refs[base.Number+i]
		b.TimestampMS = i * 1000
		refs[b.Number] = b
	}
	reads := tailHeaderReads{number: func(_ context.Context, tag string) (domain.BlockRef, error) {
		return beaconTailHeader(refs, tag)
	}}
	if err := view.admitTail(t.Context(), head, base, reads); err != nil {
		t.Fatal(err)
	}
	want := refs[base.Number+1]
	if view.firstAncestor != want || !expiredPinnedTail(base, head, view.firstAncestor, 4000, 2500) {
		t.Fatal("missing earliest admitted execution header")
	}
	bad := want
	bad.ParentHash = "conflict"
	refs[bad.Number] = bad
	if err := view.admitTail(t.Context(), head, base, reads); err == nil || view.firstAncestor != want {
		t.Fatal("failed ancestry walk replaced the admitted clock")
	}
}
