package ingest

import "xone/chain-parser-go/internal/domain"

// StagedPoolState is the archived payload shared by the owner and the offline decoder.
type StagedPoolState struct {
	Block     domain.BlockRef                `json:"block"`
	Pools     []domain.Pool                  `json:"pools"`
	Swaps     []domain.SwapFact              `json:"swaps"`
	Liquidity []domain.LiquidityFact         `json:"liquidity,omitempty"`
	NativeV3  *domain.NativeV3ReceiptWitness `json:"native_v3,omitempty"`
}

func (s StagedPoolState) Facts() domain.FactBlock {
	return domain.FactBlock{Block: s.Block, Swaps: s.Swaps, Liquidity: s.Liquidity, NativeV3: s.NativeV3}
}
