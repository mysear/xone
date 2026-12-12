package reducer

import (
	"errors"
	"math/big"
	"strings"

	"xone/chain-parser-go/internal/domain"
)

type v2ReplayPair struct {
	protocol   string
	reserves   [2]*big.Int
	cumulative [2]*big.Int
	timestamp  uint32
	observed   bool
}

type v2FactSync struct {
	event  *domain.LiquidityFact
	before [2]*big.Int
	after  [2]*big.Int
}

func (sync v2FactSync) matches(pool, hash string, tx, index uint64) bool {
	return sync.event != nil && index > 0 && sync.event.LogIndex == index-1 && sync.event.PoolID == pool &&
		sync.event.TxHash == hash && sync.event.TxIndex == tx
}

// Validate the Pair reserve and price updates across the committed parent.
// Older journal decoders may expose swaps without their companion Sync facts.
func validateV2ParentTransitions(parent, child domain.Snapshot, blocks []domain.FactBlock, decoder string) error {
	if !strings.Contains(decoder, domain.PairLiquidityDecoderSuffix) || len(blocks) == 0 {
		return nil
	}
	base, _ := domain.SplitTridentSwapDecoder(domain.SettlementDecoderBase(decoder))
	bsc := base == domain.NativeBNBV2SwapDecoder || base == domain.NativeBNBPancakeSwapDecoder
	covered := func(pool domain.Pool) bool {
		if bsc && pool.HasPancakeV2Swap() {
			return true
		}
		return pool.Protocol == domain.V2CompleteProtocol && pool.V2 != nil && pool.V2.Swap != nil
	}
	known := make(map[string]domain.Pool)
	for _, pool := range parent.Pools {
		if covered(pool) {
			known[pool.PoolID] = pool
		}
	}
	pairs := make(map[string]*v2ReplayPair)
	for _, pool := range child.Pools {
		prior, ok := known[pool.PoolID]
		if !ok || !covered(pool) {
			continue
		}
		expectedCode := domain.V2CompletePairCodeSHA256
		if pool.HasPancakeV2Swap() {
			expectedCode = domain.PancakeV2PairCodeSHA256
		}
		if prior.Protocol != pool.Protocol || prior.Token0 != pool.Token0 || prior.Token1 != pool.Token1 || prior.V2.Factory != pool.V2.Factory ||
			prior.V2.CodeSHA256 != expectedCode || pool.V2.CodeSHA256 != prior.V2.CodeSHA256 {
			return errors.New("FACT_V2_COMPLETE_POOL_IDENTITY")
		}
		clock := prior.V2.Swap
		pairs[pool.PoolID] = &v2ReplayPair{
			protocol:   pool.Protocol,
			reserves:   [2]*big.Int{prior.Reserve0.Big(), prior.Reserve1.Big()},
			cumulative: [2]*big.Int{clock.Price0CumulativeLast.Big(), clock.Price1CumulativeLast.Big()},
			timestamp:  clock.BlockTimestampLast,
		}
	}
	if len(pairs) == 0 {
		return nil
	}
	if !blocks[0].Block.Extends(parent.Reference.Block) || blocks[len(blocks)-1].Block != child.Reference.Block {
		return errors.New("FACT_V2_COMPLETE_PARENT_ANCHOR")
	}
	modulus := new(big.Int).Lsh(big.NewInt(1), 256)
	for _, block := range blocks {
		timestamp := uint32(block.Block.TimestampMS / 1000)
		syncs := make(map[uint64]v2FactSync)
		for i := range block.Liquidity {
			event := &block.Liquidity[i]
			pair := pairs[event.PoolID]
			if pair == nil {
				continue
			}
			switch event.Kind {
			case "SYNC":
				reserves := [2]*big.Int{event.Amount0.Big(), event.Amount1.Big()}
				for _, reserve := range reserves {
					if reserve == nil || reserve.Sign() < 0 || reserve.BitLen() > 112 {
						return errors.New("FACT_V2_COMPLETE_RESERVE_WIDTH")
					}
				}
				syncs[event.LogIndex] = v2FactSync{event: event, before: pair.reserves, after: reserves}
				pair.update(reserves, timestamp, modulus)
			case "MINT", "BURN":
				sync := syncs[event.LogIndex-1]
				if !sync.matches(event.PoolID, event.TxHash, event.TxIndex, event.LogIndex) {
					return errors.New("FACT_V2_COMPLETE_SYNC_REQUIRED")
				}
				if event.Kind == "MINT" {
					amounts := [2]*big.Int{event.Amount0.Big(), event.Amount1.Big()}
					if err := domain.ValidateV2CompleteMintReserves(sync.before, sync.after, amounts); err != nil {
						return err
					}
				}
			}
		}
		for _, swap := range block.Swaps {
			pair := pairs[swap.PoolID]
			if pair == nil {
				continue
			}
			sync := syncs[swap.LogIndex-1]
			if !sync.matches(swap.PoolID, swap.TxHash, swap.TxIndex, swap.LogIndex) {
				return errors.New("FACT_V2_COMPLETE_SYNC_REQUIRED")
			}
			amounts := [4]*big.Int{swap.Amount0In.Big(), swap.Amount1In.Big(), swap.Amount0Out.Big(), swap.Amount1Out.Big()}
			if err := domain.ValidateV2CompleteSwapReserves(pair.protocol, sync.before, sync.after, amounts); err != nil {
				return err
			}
		}
	}
	for _, pool := range child.Pools {
		pair := pairs[pool.PoolID]
		if pair == nil || (!pair.observed && !pool.HasPancakeV2Swap()) {
			continue
		}
		if !pair.observed && (pool.Reserve0.String() != pair.reserves[0].String() || pool.Reserve1.String() != pair.reserves[1].String()) {
			return errors.New("V2_COMPLETE_RESERVES_CHANGED_WITHOUT_SYNC")
		}
		// ValidateFacts already compares the final Sync against the reserves.
		clock := pool.V2.Swap
		if clock.BlockTimestampLast != pair.timestamp || clock.Price0CumulativeLast.String() != pair.cumulative[0].String() ||
			clock.Price1CumulativeLast.String() != pair.cumulative[1].String() {
			return errors.New("FACT_V2_COMPLETE_POST_CLOCK")
		}
	}
	return nil
}

func (p *v2ReplayPair) update(reserves [2]*big.Int, timestamp uint32, modulus *big.Int) {
	elapsed := timestamp - p.timestamp // Uint32 rollover is part of the original Pair ABI.
	if elapsed != 0 && p.reserves[0].Sign() != 0 && p.reserves[1].Sign() != 0 {
		for side, accumulator := range p.cumulative {
			price := new(big.Int).Lsh(p.reserves[1-side], 112)
			price.Quo(price, p.reserves[side])
			price.Mul(price, new(big.Int).SetUint64(uint64(elapsed)))
			accumulator.Add(accumulator, price).Mod(accumulator, modulus)
		}
	}
	p.reserves, p.timestamp, p.observed = reserves, timestamp, true
}
