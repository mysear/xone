package service

import (
	"context"
	"testing"
	"time"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/rpc"
)

func TestBaselineRPCSelectionExpiryAndCooldown(t *testing.T) {
	now := time.Now()
	var a, b baselineProvider
	if a.before(b, now) || b.before(a, now) {
		t.Fatal("a tie must keep configuration order")
	}
	a.record(now, 20*time.Millisecond)
	if !b.before(a, now) {
		t.Fatal("unseen peer was not sampled")
	}
	b.record(now.Add(time.Second), 8*time.Millisecond)
	b.record(now.Add(2*time.Second), 12*time.Millisecond)
	if b.estimate != 10*time.Millisecond || !b.before(a, now.Add(2*time.Second)) {
		t.Fatal("qualified read costs did not determine priority")
	}
	b.failure = now.Add(3 * time.Second)
	if !a.before(b, b.failure) || !b.before(a, b.failure.Add(baselineCooldown)) {
		t.Fatal("cooldown must expire without losing a usable estimate")
	}
	if !a.before(b, now.Add(baselineSampleTTL)) {
		t.Fatal("expired peer needs a fresh measurement")
	}
	a.record(now.Add(baselineSampleTTL), time.Second)
	if a.estimate != time.Second {
		t.Fatal("expired estimate biased fresh sample")
	}
}

func TestBaselineRPCSelectionScopeIsolation(t *testing.T) {
	var state baselineSelection
	chain := config.Chain{Key: "evm:1", Pools: []config.PoolConfig{{ID: "a"}}}
	peers := []rpc.ProviderObservation{{ID: "first"}, {ID: "second"}}
	begin := func() *baselineSample {
		t.Helper()
		_, sample, err := state.begin(context.Background(), chain, peers)
		if err != nil || sample == nil {
			t.Fatalf("selection unavailable: %v", err)
		}
		return sample
	}
	first := begin()
	first.preferred.record(time.Now(), time.Second)
	if begin().preferred.id != "second" {
		t.Fatal("expected cold second source")
	}
	chain.Pools[0].ID = "b"
	if begin().preferred.id != "first" {
		t.Fatal("different scope reused old samples")
	}
	chain.Pools[0].ID = "a"
	if current := begin(); current.preferred == first.preferred || current.preferred.successes != 0 {
		t.Fatal("retired scope revived")
	}
	peers[0].Quarantined = true
	if begin().preferred.id != "second" {
		t.Fatal("selected quarantined peer")
	}
}

func TestBaselineRPCSelectionBudgetsForPromotionAndRecovery(t *testing.T) {
	now := time.Now()
	peers := []rpc.ProviderObservation{{ID: "a"}, {ID: "b"}, {ID: "c"}}
	state := baselineSelection{providers: make([]baselineProvider, len(peers))}
	a, b, c := &state.providers[0], &state.providers[1], &state.providers[2]
	b.record(now, 1300*time.Millisecond)
	c.record(now, 1400*time.Millisecond)
	if cost, reserve, alone := state.budget(a, peers, now); cost != 0 || reserve != b.estimate || alone {
		t.Fatal("cold probe failed to protect fastest proven alternative")
	}
	a.failure = now
	peers[2].Quarantined = true
	if cost, reserve, alone := state.budget(b, peers, now); cost != b.estimate || reserve != 0 || !alone {
		t.Fatal("healthy promoted peer must retain its measured budget")
	}
	b.failure = now.Add(time.Second)
	if !a.before(*b, b.failure) {
		t.Fatal("all failed peers must rotate in order of last failure")
	}
	if cost, reserve, alone := state.budget(b, peers, b.failure); cost != 0 || reserve != 0 || alone {
		t.Fatal("cooling endpoint cannot claim the remaining window")
	}
	if cost, reserve, alone := state.budget(b, peers, now.Add(baselineSampleTTL)); cost != 0 || reserve != 0 || alone {
		t.Fatal("expired observations cannot reserve budget")
	}
}
