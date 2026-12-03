package provenance

import (
	"math/big"
	"testing"

	"github.com/ethereum/go-ethereum/consensus/misc/eip4844"
	"github.com/ethereum/go-ethereum/core/types"
	"github.com/ethereum/go-ethereum/params"
)

func TestMainnetBlobGasTransitionMatchesGeth(t *testing.T) {
	config := params.MainnetChainConfig
	for _, time := range []*uint64{config.CancunTime, config.PragueTime, config.OsakaTime, config.BPO1Time, config.BPO2Time} {
		for _, baseFee := range []uint64{0, 16, 17, 1_000_000_000} {
			for _, excess := range []uint64{0, 1_310_720, 67_108_864} {
				used := eip4844.MaxBlobGasPerBlock(config, *time-1)
				parent := &types.Header{Number: big.NewInt(25_000_000), Time: *time - 1, BaseFee: new(big.Int).SetUint64(baseFee)}
				if *time != *config.CancunTime {
					parent.ExcessBlobGas, parent.BlobGasUsed = &excess, &used
				}
				want := eip4844.CalcExcessBlobGas(config, parent, *time)
				child := &types.Header{Number: big.NewInt(25_000_001), Time: *time, ExcessBlobGas: &want}
				if err := VerifyMainnetBlobGasTransition(parent, child); err != nil {
					t.Fatalf("time %d, base fee %d, excess %d, want %d: %v", *time, baseFee, excess, want, err)
				}
				want++
				if err := VerifyMainnetBlobGasTransition(parent, child); err == nil {
					t.Fatalf("accepted altered excess at time %d, base fee %d, excess %d", *time, baseFee, excess)
				}
			}
		}
	}
}
