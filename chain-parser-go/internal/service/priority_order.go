package service

import (
	"slices"
	"sort"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
)

// The hints only schedule reads. They never supply pool identities or state.
type startupOrder struct {
	recent, tokens, protocols map[string]int
}

func newStartupOrder(p *config.StartupPriority) startupOrder {
	// Higher weights sort first. Missing hints have weight zero.
	weights := func(list []string) map[string]int {
		ranks := make(map[string]int, len(list))
		for i, value := range list {
			ranks[value] = len(list) - i
		}
		return ranks
	}
	return startupOrder{weights(p.RecentPools), weights(p.CoreTokens), weights(p.Protocols)}
}

type startupRank [5]int

func (o startupOrder) rank(id, protocol, token0, token1 string, multi *config.MultiAssetConfig) startupRank {
	// Compare the best two distinct core assets, independently of token
	// direction. A multi-asset pool can match beyond its displayed pair.
	first, second := 0, 0
	consider := func(token string) {
		score := o.tokens[token]
		if score > first {
			first, second = score, first
		} else if score != first && score > second {
			second = score
		}
	}
	consider(token0)
	consider(token1)
	if multi != nil {
		for _, asset := range multi.Tokens {
			consider(asset.Token)
		}
	}
	count := 0
	if first != 0 {
		count++
	}
	if second != 0 {
		count++
	}
	return startupRank{o.recent[id], count, first, second, o.protocols[protocol]}
}

func (r startupRank) before(other startupRank) bool {
	return slices.Compare(r[:], other[:]) > 0
}

func selectInitialPools(chain config.Chain, wanted map[string]bool) {
	if chain.StartupPriority == nil || len(chain.Pools) <= initialOwnerPoolLimit {
		for i := range chain.Pools {
			wanted[chain.Pools[i].ID] = true
			if len(wanted) == initialOwnerPoolLimit {
				break
			}
		}
		return
	}
	order := newStartupOrder(chain.StartupPriority)
	type seed struct {
		id   string
		rank startupRank
	}
	// Only keep the bounded prefix. Inserting after equals preserves the
	// configured order, including ties across the cutoff.
	seeds := make([]seed, 0, initialOwnerPoolLimit+1)
	for i := range chain.Pools {
		p := &chain.Pools[i]
		rank := order.rank(p.ID, p.Protocol, p.Token0, p.Token1, p.MultiAsset)
		pos := sort.Search(len(seeds), func(i int) bool { return rank.before(seeds[i].rank) })
		if pos < initialOwnerPoolLimit {
			seeds = slices.Insert(seeds, pos, seed{p.ID, rank})
			seeds = seeds[:min(len(seeds), initialOwnerPoolLimit)]
		}
	}
	for _, seed := range seeds {
		wanted[seed.id] = true
	}
}

// Use only the protocol known from the creation evidence. In particular,
// Pancake V3's optional LM extension requires a subsequent current-state read.
func candidateProtocol(c ingest.FactoryCandidate) string {
	switch c.Version {
	case ingest.AerodromeV2Factory, ingest.VelodromeV2Factory:
		if c.Stable {
			return c.Version + "-stable"
		}
		return c.Version + "-volatile"
	case ingest.SlipstreamFactory:
		return domain.SlipstreamContextProtocol
	default:
		return c.Version
	}
}

func (o startupOrder) orderCandidates(candidates []ingest.FactoryCandidate) {
	// Discover returns a private slice from one verified block in log order.
	// Keep the entire batch so deferred candidates can yield to later ones.
	ranks := make(map[string]startupRank, len(candidates))
	for _, c := range candidates {
		ranks[c.ID] = o.rank(c.Pool, candidateProtocol(c), c.Token0, c.Token1, nil)
	}
	sort.Slice(candidates, func(i, j int) bool {
		a, b := &candidates[i], &candidates[j]
		if left, right := ranks[a.ID], ranks[b.ID]; left != right {
			return left.before(right)
		}
		return a.LogIndex < b.LogIndex
	})
}
