package journal

import (
	"context"
	"encoding/hex"
	"errors"
	"math/big"
	"strings"
	"xone/chain-parser-go/internal/domain"
	pb "xone/common/protoc/golang/dexpb"
)

func factBlockToProto(b domain.BlockRef) (*pb.BlockRef, error) {
	h, e := hex.DecodeString(strings.TrimPrefix(b.Hash, "0x"))
	if e != nil || len(h) != 32 {
		return nil, errors.New("FACT_HASH_WIDTH")
	}
	p, e := hex.DecodeString(strings.TrimPrefix(b.ParentHash, "0x"))
	if e != nil || len(p) != 32 {
		return nil, errors.New("FACT_HASH_WIDTH")
	}
	return &pb.BlockRef{ChainKey: b.ChainKey, NumberOrSlot: b.Number, Hash: h, ParentHash: p, TimestampMs: b.TimestampMS}, nil
}
func factBlockFromProto(b *pb.BlockRef) (domain.BlockRef, error) {
	if b == nil || len(b.Hash) != 32 || len(b.ParentHash) != 32 {
		return domain.BlockRef{}, errors.New("FACT_HASH_WIDTH")
	}
	return domain.BlockRef{ChainKey: b.ChainKey, Number: b.NumberOrSlot, Hash: "0x" + hex.EncodeToString(b.Hash), ParentHash: "0x" + hex.EncodeToString(b.ParentHash), TimestampMS: b.TimestampMs}, nil
}
func concentratedStateToProto(state *domain.ConcentratedSwapState) (*pb.ConcentratedSwapState, error) {
	if state == nil {
		return nil, nil
	}
	price, err := state.SqrtPriceX96.Bytes()
	if err != nil {
		return nil, err
	}
	liquidity, err := state.Liquidity.Bytes()
	if err != nil {
		return nil, err
	}
	return &pb.ConcentratedSwapState{SqrtPriceX96: &pb.Amount{Uint256Be: price}, Tick: state.Tick, Liquidity: &pb.Amount{Uint256Be: liquidity}}, nil
}

func concentratedStateFromProto(state *pb.ConcentratedSwapState) (*domain.ConcentratedSwapState, error) {
	if state == nil {
		return nil, nil
	}
	if state.SqrtPriceX96 == nil || state.Liquidity == nil {
		return nil, errors.New("FACT_AMOUNT_REQUIRED")
	}
	price, err := domain.AmountFromBytes(state.SqrtPriceX96.Uint256Be)
	if err != nil {
		return nil, err
	}
	liquidity, err := domain.AmountFromBytes(state.Liquidity.Uint256Be)
	if err != nil {
		return nil, err
	}
	return &domain.ConcentratedSwapState{SqrtPriceX96: price, Tick: state.Tick, Liquidity: liquidity}, nil
}

func singletonPositionToProto(change *domain.SingletonPositionChange) (*pb.SingletonPositionChange, error) {
	if change == nil {
		return nil, nil
	}
	salt, err := hex.DecodeString(strings.TrimPrefix(change.Salt, "0x"))
	if err != nil || len(salt) != 32 {
		return nil, errors.New("FACT_POSITION_SALT")
	}
	return &pb.SingletonPositionChange{Owner: change.Owner, TickLower: change.TickLower,
		TickUpper: change.TickUpper, LiquidityDelta: change.LiquidityDelta, Salt: salt}, nil
}

func singletonPositionFromProto(change *pb.SingletonPositionChange) (*domain.SingletonPositionChange, error) {
	if change == nil {
		return nil, nil
	}
	if len(change.Salt) != 32 {
		return nil, errors.New("FACT_POSITION_SALT")
	}
	return &domain.SingletonPositionChange{Owner: change.Owner, TickLower: change.TickLower,
		TickUpper: change.TickUpper, LiquidityDelta: change.LiquidityDelta, Salt: "0x" + hex.EncodeToString(change.Salt)}, nil
}

func factsToProto(f *domain.FactBatch) (*pb.FactBatch, error) {
	if f == nil {
		return nil, nil
	}
	out := &pb.FactBatch{SchemaVersion: f.SchemaVersion, DecoderVersion: f.DecoderVersion}
	for _, block := range f.Blocks {
		b, e := factBlockToProto(block.Block)
		if e != nil {
			return nil, e
		}
		entry := &pb.FactBlock{Block: b}
		for _, s := range block.Swaps {
			tx, e := hex.DecodeString(strings.TrimPrefix(s.TxHash, "0x"))
			if e != nil || len(tx) != 32 {
				return nil, errors.New("FACT_TX_WIDTH")
			}
			amounts := []*pb.Amount{}
			for _, amount := range []domain.Amount{s.Amount0In, s.Amount1In, s.Amount0Out, s.Amount1Out} {
				raw, e := amount.Bytes()
				if e != nil {
					return nil, e
				}
				amounts = append(amounts, &pb.Amount{Uint256Be: raw})
			}
			state, err := concentratedStateToProto(s.Concentrated)
			if err != nil {
				return nil, err
			}
			fact := &pb.SwapFact{Concentrated: state, LfjBinId: s.LFJBinID, AmountUnit: s.AmountUnit, EventId: s.EventID, TxHash: tx, TxIndex: s.TxIndex, LogIndex: s.LogIndex, PoolId: s.PoolID, Token0: s.Token0, Token1: s.Token1, Amount0In: amounts[0], Amount1In: amounts[1], Amount0Out: amounts[2], Amount1Out: amounts[3]}
			if fee := s.InfinityFee; fee != nil {
				fact.InfinityFee = &pb.InfinityCLFactFee{TotalPips: fee.TotalPips, ProtocolPips: fee.ProtocolPips}
			}
			entry.Swaps = append(entry.Swaps, fact)
		}
		for _, event := range block.Liquidity {
			tx, err := hex.DecodeString(strings.TrimPrefix(event.TxHash, "0x"))
			if err != nil || len(tx) != 32 {
				return nil, errors.New("FACT_TX_WIDTH")
			}
			v4, err := singletonPositionToProto(event.V4Position)
			if err != nil {
				return nil, err
			}
			infinity, err := singletonPositionToProto(event.InfinityCLPosition)
			if err != nil {
				return nil, err
			}
			var amount0, amount1 *pb.Amount
			if v4 == nil && infinity == nil {
				first, err := event.Amount0.Bytes()
				if err != nil {
					return nil, err
				}
				second, err := event.Amount1.Bytes()
				if err != nil {
					return nil, err
				}
				amount0, amount1 = &pb.Amount{Uint256Be: first}, &pb.Amount{Uint256Be: second}
			}
			var concentrated *pb.ConcentratedLiquidityChange
			if change := event.Concentrated; change != nil {
				raw, err := change.Liquidity.Bytes()
				if err != nil {
					return nil, err
				}
				concentrated = &pb.ConcentratedLiquidityChange{Owner: change.Owner,
					TickLower: change.TickLower, TickUpper: change.TickUpper, Liquidity: &pb.Amount{Uint256Be: raw}}
			}
			initialization, err := concentratedStateToProto(event.Initialization)
			if err != nil {
				return nil, err
			}
			entry.Liquidity = append(entry.Liquidity, &pb.LiquidityFact{
				Initialization: initialization,
				EventId:        event.EventID, TxHash: tx, TxIndex: event.TxIndex, LogIndex: event.LogIndex,
				PoolId: event.PoolID, Token0: event.Token0, Token1: event.Token1, Kind: event.Kind,
				Sender: event.Sender, Recipient: event.Recipient, AmountUnit: event.AmountUnit,
				Amount0: amount0, Amount1: amount1, Concentrated: concentrated,
				V4Position: v4, InfinityClPosition: infinity,
			})
		}
		out.Blocks = append(out.Blocks, entry)
	}
	for _, b := range f.RevertedBlocks {
		v, e := factBlockToProto(b)
		if e != nil {
			return nil, e
		}
		out.RevertedBlocks = append(out.RevertedBlocks, v)
	}
	return out, nil
}
func factsFromProto(f *pb.FactBatch) (*domain.FactBatch, error) {
	if f == nil {
		return nil, nil
	}
	out := &domain.FactBatch{SchemaVersion: f.SchemaVersion, DecoderVersion: f.DecoderVersion, Blocks: []domain.FactBlock{}, RevertedBlocks: []domain.BlockRef{}}
	for _, b := range f.Blocks {
		block, e := factBlockFromProto(b.Block)
		if e != nil {
			return nil, e
		}
		entry := domain.FactBlock{Block: block, Swaps: []domain.SwapFact{}}
		for _, s := range b.Swaps {
			if len(s.TxHash) != 32 {
				return nil, errors.New("FACT_TX_WIDTH")
			}
			amounts := []domain.Amount{}
			for _, a := range []*pb.Amount{s.Amount0In, s.Amount1In, s.Amount0Out, s.Amount1Out} {
				if a == nil {
					return nil, errors.New("FACT_AMOUNT_REQUIRED")
				}
				v, e := domain.AmountFromBytes(a.Uint256Be)
				if e != nil {
					return nil, e
				}
				amounts = append(amounts, v)
			}
			state, err := concentratedStateFromProto(s.Concentrated)
			if err != nil {
				return nil, err
			}
			fact := domain.SwapFact{Concentrated: state, LFJBinID: s.LfjBinId, AmountUnit: s.AmountUnit, EventID: s.EventId, TxHash: "0x" + hex.EncodeToString(s.TxHash), TxIndex: s.TxIndex, LogIndex: s.LogIndex, PoolID: s.PoolId, Token0: s.Token0, Token1: s.Token1, Amount0In: amounts[0], Amount1In: amounts[1], Amount0Out: amounts[2], Amount1Out: amounts[3]}
			if fee := s.InfinityFee; fee != nil {
				fact.InfinityFee = &domain.InfinityCLHistoryFee{TotalPips: fee.TotalPips, ProtocolPips: fee.ProtocolPips}
			}
			entry.Swaps = append(entry.Swaps, fact)
		}
		for _, event := range b.Liquidity {
			if event == nil || len(event.TxHash) != 32 {
				return nil, errors.New("FACT_TX_WIDTH")
			}
			v4, err := singletonPositionFromProto(event.V4Position)
			if err != nil {
				return nil, err
			}
			infinity, err := singletonPositionFromProto(event.InfinityClPosition)
			if err != nil {
				return nil, err
			}
			var amount0, amount1 domain.Amount
			if v4 == nil && infinity == nil {
				if event.Amount0 == nil || event.Amount1 == nil {
					return nil, errors.New("FACT_AMOUNT_REQUIRED")
				}
				if amount0, err = domain.AmountFromBytes(event.Amount0.Uint256Be); err != nil {
					return nil, err
				}
				if amount1, err = domain.AmountFromBytes(event.Amount1.Uint256Be); err != nil {
					return nil, err
				}
			} else if event.Amount0 != nil || event.Amount1 != nil {
				return nil, errors.New("FACT_POSITION_AMOUNT")
			}
			var concentrated *domain.ConcentratedLiquidityChange
			if change := event.Concentrated; change != nil {
				if change.Liquidity == nil {
					return nil, errors.New("FACT_AMOUNT_REQUIRED")
				}
				amount, err := domain.AmountFromBytes(change.Liquidity.Uint256Be)
				if err != nil {
					return nil, err
				}
				concentrated = &domain.ConcentratedLiquidityChange{Owner: change.Owner,
					TickLower: change.TickLower, TickUpper: change.TickUpper, Liquidity: amount}
			}
			initialization, err := concentratedStateFromProto(event.Initialization)
			if err != nil {
				return nil, err
			}
			entry.Liquidity = append(entry.Liquidity, domain.LiquidityFact{
				Initialization: initialization,
				EventID:        event.EventId, TxHash: "0x" + hex.EncodeToString(event.TxHash),
				TxIndex: event.TxIndex, LogIndex: event.LogIndex, PoolID: event.PoolId,
				Token0: event.Token0, Token1: event.Token1, Kind: event.Kind,
				Sender: event.Sender, Recipient: event.Recipient, AmountUnit: event.AmountUnit,
				Amount0: amount0, Amount1: amount1,
				Concentrated: concentrated,
				V4Position:   v4, InfinityCLPosition: infinity,
			})
		}
		out.Blocks = append(out.Blocks, entry)
	}
	for _, b := range f.RevertedBlocks {
		v, e := factBlockFromProto(b)
		if e != nil {
			return nil, e
		}
		out.RevertedBlocks = append(out.RevertedBlocks, v)
	}
	return out, nil
}
func (u Unit) ValidateFacts() error {
	if u.NormalizedFacts == nil {
		return nil
	}
	decoder, singletonVersion := domain.SplitSingletonJournalDecoder(u.NormalizedFacts.DecoderVersion)
	decoder, fullCL := domain.SplitCLJournalDecoder(decoder)
	singleton := singletonVersion != 0
	if _, v4, infinity := domain.SplitSingletonHistoryDecoder(decoder); v4 != 0 || infinity {
		return errors.New("FACT_POOL_SCOPE")
	}
	decoder, clSwap, clInit := domain.SplitConcentratedStateDecoder(decoder)
	decoder, clLiquidity := strings.CutSuffix(decoder, domain.CLLiquidityDecoderSuffix)
	decoder, pairLiquidity := strings.CutSuffix(decoder, domain.PairLiquidityDecoderSuffix)
	clSwap, clInit, clLiquidity = clSwap || fullCL, clInit || fullCL, clLiquidity || fullCL
	version, trident := domain.SplitTridentSwapDecoder(decoder)
	if version == domain.NativeAvalancheV3HistoryDecoder || version == domain.AvalancheLFJHistoryDecoder ||
		version == domain.AvalancheLFJLegacyHistoryDecoder {
		return errors.New("FACT_POOL_SCOPE")
	}
	if e := u.NormalizedFacts.Validate(u.Kind, u.Snapshot.Reference.Block); e != nil {
		return e
	}
	pools := map[string]domain.Pool{}
	singletonPools := map[string]*domain.SingletonCLState{}
	var pancakeScope, pancakeV3Scope, ethereumScope, uniswapV3Scope, opStackScope, slipstreamScope, lfjScope, sushiScope, tridentScope, fullCLScope bool
	for _, p := range u.Snapshot.Pools {
		pools[p.PoolID] = p
		fullCLScope = fullCLScope || fullCL && p.ChainKey == u.Snapshot.Reference.Block.ChainKey && domain.NativeV3JournalPool(version, p)
		if singleton && domain.SingletonFactPool(p) && p.ChainKey == u.Snapshot.Reference.Block.ChainKey {
			singletonPools[p.PoolID] = p.SingletonCL
		}
		pancakeScope = pancakeScope || p.Protocol == "pancake-v2" && p.ChainKey == "evm:56" && p.V2 != nil
		pancakeV3Scope = pancakeV3Scope || domain.NativeBNBV3FactPool(p)
		ethereumScope = ethereumScope || domain.NativeEthereumV2FactPool(p)
		uniswapV3Scope = uniswapV3Scope || p.ChainKey == u.Snapshot.Reference.Block.ChainKey && domain.NativeUniswapV3FactPool(p)
		opStackScope = opStackScope || p.ChainKey == u.Snapshot.Reference.Block.ChainKey && domain.NativeOPStackV2FactPool(p)
		slipstreamScope = slipstreamScope || domain.NativeSlipstreamFactPool(p)
		lfjScope = lfjScope || domain.NativeAvalancheLFJFactPool(p)
		sushiScope = sushiScope || domain.NativeArbitrumSushiFactPool(p)
		tridentScope = tridentScope || p.Protocol == domain.TridentProtocol && p.TridentConstantProduct != nil
	}
	if singleton && len(singletonPools) == 0 {
		return errors.New("FACT_POOL_SCOPE")
	}
	if fullCL && !fullCLScope {
		return errors.New("FACT_POOL_SCOPE")
	}
	nativeBNB := version == domain.NativeBNBV2SwapDecoder
	pancakeV3 := version == domain.NativeBNBPancakeSwapDecoder
	nativeEthereum := version == domain.NativeEthereumV2SwapDecoder
	uniswapV3 := version == domain.NativeUniswapV3SwapDecoder
	opStack := version == domain.NativeOPStackSwapDecoder
	slipstream := version == domain.NativeSlipstreamSwapDecoder
	sushi := version == domain.NativeArbitrumSushiSwapDecoder
	settlement := domain.IsAvalancheSettlementDecoder(version)
	lfjBinFacts := version == domain.AvalancheLFJSettlementDecoder
	lfj := lfjBinFacts || version == domain.AvalancheLFJLegacySettlementDecoder
	if trident && !tridentScope {
		return errors.New("FACT_POOL_SCOPE")
	}
	if nativeBNB && !pancakeScope || pancakeV3 && !pancakeV3Scope || nativeEthereum && !ethereumScope || uniswapV3 && !uniswapV3Scope || opStack && !opStackScope || slipstream && !slipstreamScope || lfj && !lfjScope || sushi && !sushiScope {
		return errors.New("FACT_POOL_SCOPE")
	}
	// Fact validation has already checked block continuity and log order.
	// Keep the latest state-bearing event in the entire committed interval.
	lastSync := make(map[string]domain.LiquidityFact)
	lastBin := make(map[string]uint32)
	for _, b := range u.NormalizedFacts.Blocks {
		for _, f := range b.Liquidity {
			p, ok := pools[f.PoolID]
			if state := singletonPools[f.PoolID]; state != nil {
				change := f.V4Position
				if p.Protocol == "pancake-infinity-cl" {
					change = f.InfinityCLPosition
				}
				if p.Token0 != f.Token0 || p.Token1 != f.Token1 || state.Core.TickSpacing <= 0 ||
					(f.Initialization == nil && (change == nil || change.TickLower%state.Core.TickSpacing != 0 ||
						change.TickUpper%state.Core.TickSpacing != 0)) {
					return errors.New("FACT_POOL_SCOPE")
				}
				continue
			}
			if f.V4Position != nil || f.InfinityCLPosition != nil {
				return errors.New("FACT_POOL_SCOPE")
			}
			opPair := (opStack || slipstream) && domain.NativeOPStackV2FactPool(p)
			pair := p.Protocol == "uniswap-v2" || opPair ||
				((nativeBNB || pancakeV3) && p.Protocol == "pancake-v2" && p.V2 != nil) ||
				(nativeEthereum && domain.NativeEthereumV2FactPool(p)) ||
				((uniswapV3 || opStack || slipstream || sushi) && p.Protocol == domain.V2CompleteProtocol && p.V2 != nil && p.V2.Swap != nil) ||
				(sushi && domain.NativeArbitrumSushiFactPool(p))
			cl := ((uniswapV3 || opStack || slipstream || sushi) && domain.NativeUniswapV3FactPool(p)) ||
				(settlement && p.Protocol == "uniswap-v3" && p.ChainKey == "evm:43114" && p.V3 != nil) ||
				(pancakeV3 && domain.NativeBNBV3FactPool(p)) ||
				(slipstream && domain.NativeSlipstreamFactPool(p))
			valid := pairLiquidity && f.Initialization == nil && f.AmountUnit == domain.TokenAtomAmountUnit && f.Concentrated == nil && pair ||
				clLiquidity && f.AmountUnit == domain.TokenAtomAmountUnit && f.Concentrated != nil && cl ||
				clInit && f.Initialization != nil && cl ||
				trident && f.AmountUnit == domain.BentoBoxShareAmountUnit &&
					p.Protocol == domain.TridentProtocol && p.TridentConstantProduct != nil
			if !ok || !valid ||
				p.ChainKey != b.Block.ChainKey || p.Token0 != f.Token0 || p.Token1 != f.Token1 {
				return errors.New("FACT_POOL_SCOPE")
			}
			if change := f.Concentrated; change != nil {
				core := p.ConcentratedCore()
				if core == nil || core.TickSpacing <= 0 ||
					change.TickLower%core.TickSpacing != 0 || change.TickUpper%core.TickSpacing != 0 {
					return errors.New("FACT_CL_TICK_SPACING")
				}
			}
			if f.Kind == "SYNC" && !opPair && (f.Amount0.Big().BitLen() > 112 || f.Amount1.Big().BitLen() > 112) {
				return errors.New("FACT_LIQUIDITY_AMOUNT")
			}
			if f.Kind == "SYNC" {
				lastSync[f.PoolID] = f
			}
		}
		for _, f := range b.Swaps {
			p, ok := pools[f.PoolID]
			if state := singletonPools[f.PoolID]; state != nil {
				if p.Token0 != f.Token0 || p.Token1 != f.Token1 || f.Concentrated == nil || f.AmountUnit != "" ||
					f.LFJBinID != nil || (f.InfinityFee != nil) != (p.Protocol == "pancake-infinity-cl") {
					return errors.New("FACT_POOL_SCOPE")
				}
				if fee := f.InfinityFee; fee != nil && fee.TotalPips != state.LPFee+fee.ProtocolPips-state.LPFee*fee.ProtocolPips/1_000_000 {
					return errors.New("FACT_INFINITY_CL_FEE")
				}
				continue
			}
			if f.InfinityFee != nil {
				return errors.New("FACT_POOL_SCOPE")
			}
			if (f.Concentrated != nil) != ((clSwap || clInit) && p.ConcentratedCore() != nil) {
				return errors.New("FACT_CL_SWAP_STATE")
			}
			if (f.LFJBinID != nil) != (lfjBinFacts && domain.NativeAvalancheLFJFactPool(p)) {
				return errors.New("FACT_LFJ_BIN_ID")
			}
			if (f.AmountUnit == domain.BentoBoxShareAmountUnit) != (p.TridentConstantProduct != nil) {
				return errors.New("FACT_AMOUNT_UNIT")
			}
			uniswapPool := (uniswapV3 || opStack || slipstream || sushi) && p.ChainKey == b.Block.ChainKey && (domain.NativeUniswapV3FactPool(p) ||
				p.Protocol == domain.V2CompleteProtocol && p.V2 != nil && p.V2.Swap != nil)
			if !ok || (p.Protocol != "uniswap-v2" && !((nativeBNB || pancakeV3) && p.Protocol == "pancake-v2" && p.ChainKey == "evm:56" && p.V2 != nil) &&
				!(pancakeV3 && domain.NativeBNBV3FactPool(p)) &&
				!(nativeEthereum && domain.NativeEthereumV2FactPool(p)) &&
				!((opStack || slipstream) && p.ChainKey == b.Block.ChainKey && domain.NativeOPStackV2FactPool(p)) &&
				!(slipstream && domain.NativeSlipstreamFactPool(p)) &&
				!(sushi && domain.NativeArbitrumSushiFactPool(p)) &&
				!(lfj && domain.NativeAvalancheLFJFactPool(p)) &&
				!uniswapPool &&
				!(trident && p.Protocol == domain.TridentProtocol && p.TridentConstantProduct != nil) &&
				!(settlement && p.Protocol == "uniswap-v3" && p.ChainKey == "evm:43114" && p.V3 != nil)) ||
				p.Token0 != f.Token0 || p.Token1 != f.Token1 {
				return errors.New("FACT_POOL_SCOPE")
			}
			if f.LFJBinID != nil {
				lastBin[f.PoolID] = *f.LFJBinID
			}
		}
	}
	for poolID, sync := range lastSync {
		pool := pools[poolID]
		if sync.AmountUnit == domain.BentoBoxShareAmountUnit {
			if state := pool.TridentConstantProduct; sync.Amount0 != state.Tokens[0].ReserveShares || sync.Amount1 != state.Tokens[1].ReserveShares {
				return errors.New("TRIDENT_SYNC_RESERVE_MISMATCH")
			}
		} else if sync.Amount0 != pool.Reserve0 || sync.Amount1 != pool.Reserve1 {
			return errors.New("V2_SYNC_RESERVE_MISMATCH")
		}
	}
	for poolID, bin := range lastBin {
		if domain.LfjField(pools[poolID].Lfj.Parameters, 232, 24) != uint64(bin) {
			return errors.New("LFJ_SWAP_ACTIVE_BIN_MISMATCH")
		}
	}
	if singleton {
		if err := domain.VerifySingletonFactTransitions(context.Background(), u.NormalizedFacts.Blocks, singletonPools); err != nil {
			return err
		}
	}
	if clSwap || clInit {
		return validateConcentratedSwapSnapshots(u.NormalizedFacts.Blocks, pools)
	}
	return nil
}

func validateConcentratedSwapSnapshots(blocks []domain.FactBlock, pools map[string]domain.Pool) error {
	type anchor struct {
		state        *domain.ConcentratedSwapState
		block, index uint64
		liquidity    *big.Int
	}
	last := make(map[string]anchor)
	initializedTicks := make(map[string]map[int32]*domain.V3TickLiquidity)
	seenPositions := make(map[string]bool)
	for _, block := range blocks {
		initialization := make(map[string]uint64)
		for _, event := range block.Liquidity {
			if state := event.Initialization; state != nil {
				if domain.SingletonFactPool(pools[event.PoolID]) {
					continue
				}
				if _, exists := last[event.PoolID]; exists || seenPositions[event.PoolID] {
					return errors.New("FACT_CL_INITIALIZATION_ORDER")
				}
				initialization[event.PoolID] = event.LogIndex
				initializedTicks[event.PoolID] = make(map[int32]*domain.V3TickLiquidity)
				last[event.PoolID] = anchor{state, block.Block.Number, event.LogIndex, new(big.Int)}
			}
		}
		// Only events after the last swap in this block can change its
		// reported state. A later block may have only position changes.
		for _, swap := range block.Swaps {
			if index, init := initialization[swap.PoolID]; init && swap.LogIndex <= index {
				return errors.New("FACT_CL_INITIALIZATION_ORDER")
			}
			if state := swap.Concentrated; state != nil {
				if domain.SingletonFactPool(pools[swap.PoolID]) {
					continue
				}
				last[swap.PoolID] = anchor{state, block.Block.Number, swap.LogIndex, state.Liquidity.Big()}
			}
		}
		for _, event := range block.Liquidity {
			change := event.Concentrated
			if change == nil {
				continue
			}
			if index, init := initialization[event.PoolID]; init && event.LogIndex <= index {
				return errors.New("FACT_CL_INITIALIZATION_ORDER")
			}
			seenPositions[event.PoolID] = true
			delta := change.Liquidity.Big()
			if event.Kind == "BURN" {
				delta.Neg(delta)
			}
			if ticks := initializedTicks[event.PoolID]; ticks != nil {
				core := pools[event.PoolID].ConcentratedCore()
				for side, tick := range [2]int32{change.TickLower, change.TickUpper} {
					if !core.CoversPositionTick(tick) {
						continue
					}
					if ticks[tick] == nil {
						ticks[tick] = new(domain.V3TickLiquidity)
					}
					if !ticks[tick].Apply(delta, side == 1) {
						return errors.New("V3_INITIALIZED_TICK_LIQUIDITY_WIDTH")
					}
				}
			}
			update, ok := last[event.PoolID]
			if !ok || (update.block == block.Block.Number && event.LogIndex <= update.index) ||
				update.state.Tick < change.TickLower || update.state.Tick >= change.TickUpper {
				continue
			}
			update.liquidity.Add(update.liquidity, delta)
			if update.liquidity.Sign() < 0 || update.liquidity.BitLen() > 128 {
				return errors.New("V3_ACTIVE_LIQUIDITY_WIDTH")
			}
		}
	}
	for poolID, update := range last {
		core := pools[poolID].ConcentratedCore()
		if core == nil || core.SqrtPriceX96 != update.state.SqrtPriceX96 || core.Tick != update.state.Tick {
			return errors.New("V3_PRICE_EVENT_MISMATCH")
		}
		if core.Liquidity != domain.Amount(update.liquidity.String()) {
			return errors.New("V3_ACTIVE_LIQUIDITY_MISMATCH")
		}
		if ticks := initializedTicks[poolID]; ticks != nil {
			for _, row := range core.Ticks {
				if ticks[row.Tick] == nil {
					return errors.New("V3_INITIALIZED_TICK_LIQUIDITY_MISMATCH")
				}
			}
			for tick, expected := range ticks {
				matches, err := expected.Matches(core, tick)
				if err != nil {
					return err
				}
				if !matches {
					return errors.New("V3_INITIALIZED_TICK_LIQUIDITY_MISMATCH")
				}
			}
		}
	}
	return nil
}

// Extends checks the first execution block of a validated journal commit.
func (u Unit) Extends(previous domain.BlockRef) bool {
	first := u.Snapshot.Reference.Block
	if u.NormalizedFacts != nil && domain.IsAvalancheSettlementDecoder(u.NormalizedFacts.DecoderVersion) && len(u.NormalizedFacts.Blocks) != 0 {
		first = u.NormalizedFacts.Blocks[0].Block
	}
	return first.Extends(previous)
}
