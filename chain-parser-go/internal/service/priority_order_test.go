package service

import (
	"fmt"
	"slices"
	"testing"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
)

func TestStartupPriorityStaticCutoff(t *testing.T) {
	p := &config.StartupPriority{
		CoreTokens:  []string{"a", "b", "c"},
		Protocols:   []string{"uniswap-v3", "uniswap-v2"},
		RecentPools: []string{"recent2", "recent1"},
	}
	pools := []config.PoolConfig{
		{ID: "other"},
		{ID: "v2", Protocol: "uniswap-v2"},
		{ID: "v3", Protocol: "uniswap-v3"},
		{ID: "b", Token1: "b", Protocol: "uniswap-v3"},
		{ID: "a", Token0: "a"},
		{ID: "bc", Token0: "b", Token1: "c"},
		{ID: "ac", Token0: "a", Token1: "c"},
		{ID: "ab", Token0: "a", Token1: "b"},
		{ID: "ba", Token0: "b", Token1: "a"},
		{ID: "multi", Token0: "c", Token1: "b", Protocol: "uniswap-v2",
			MultiAsset: &config.MultiAssetConfig{Tokens: []config.MultiTokenConfig{{Token: "c"}, {Token: "b"}, {Token: "a"}}}},
		{ID: "recent1", Token0: "a"},
		{ID: "recent2"},
	}
	want := []string{"recent2", "recent1", "multi", "ab", "ba", "ac", "bc", "a", "b", "v3", "v2", "other"}
	// Move the cutoff through every rank by prepending higher-priority seeds.
	for take := 1; take < len(want); take++ {
		hints := *p
		hints.RecentPools = nil
		chain := config.Chain{StartupPriority: &hints}
		for i := 0; i < initialOwnerPoolLimit-take; i++ {
			id := fmt.Sprintf("seed-%d", i)
			hints.RecentPools = append(hints.RecentPools, id)
			chain.Pools = append(chain.Pools, config.PoolConfig{ID: id})
		}
		hints.RecentPools = append(hints.RecentPools, p.RecentPools...)
		chain.Pools = append(chain.Pools, pools...)
		selected := map[string]bool{}
		selectInitialPools(chain, selected)
		if len(selected) != initialOwnerPoolLimit {
			t.Fatalf("wrong seed count: %d", len(selected))
		}
		for i, id := range want {
			if selected[id] != (i < take) {
				t.Fatalf("cutoff %d selected %s=%v", take, id, selected[id])
			}
		}
	}
}

func TestStartupPriorityFactoryOrder(t *testing.T) {
	order := newStartupOrder(&config.StartupPriority{
		RecentPools: []string{"recent"},
		CoreTokens:  []string{"token"},
		Protocols:   []string{domain.SlipstreamContextProtocol, "velodrome-v2-volatile", "aerodrome-v2-stable"},
	})
	candidates := []ingest.FactoryCandidate{
		{ID: "a", Version: ingest.AerodromeV2Factory},
		{ID: "b", Version: ingest.VelodromeV2Factory, Stable: true},
		{ID: "c", Version: ingest.AerodromeV2Factory, Stable: true},
		{ID: "d", Version: ingest.VelodromeV2Factory},
		{ID: "e", Version: ingest.SlipstreamFactory},
		{ID: "f", Version: ingest.UniswapV2Factory, Token1: "token"},
		{ID: "g", Version: ingest.UniswapV3Factory, Pool: "recent"},
	}
	for i := range candidates {
		candidates[i].LogIndex = uint64(i + 1)
	}
	original := slices.Clone(candidates)
	order.orderCandidates(candidates)
	for i, source := range []int{6, 5, 4, 3, 2, 0, 1} {
		if candidates[i] != original[source] {
			t.Fatalf("rank %d got %s, want %s", i, candidates[i].ID, original[source].ID)
		}
	}
}
