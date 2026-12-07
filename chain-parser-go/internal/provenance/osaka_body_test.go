package provenance

import (
	"math/big"
	"testing"

	"github.com/ethereum/go-ethereum/core/types"
	"github.com/ethereum/go-ethereum/params"
)

func TestMainnetOsakaBodyLimits(t *testing.T) {
	blobGas := uint64(0)
	requestsHash := types.EmptyRequestsHash
	header := &types.Header{
		Number: big.NewInt(24_000_000), Time: *params.MainnetChainConfig.OsakaTime,
		UncleHash: types.EmptyUncleHash, BlobGasUsed: &blobGas, RequestsHash: &requestsHash,
	}
	for _, tc := range []struct {
		name string
		gas  uint64
		data []byte
		want string
	}{
		{"at-cap", params.MaxTxGas, nil, ""},
		{"above-cap", params.MaxTxGas + 1, nil, "BLOCK_INTEGRITY_OSAKA_TX_GAS_LIMIT"},
		{"oversized-body", params.MaxTxGas, make([]byte, maxOsakaBlockRLPBytes), "BLOCK_INTEGRITY_OSAKA_BLOCK_SIZE"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			tx := types.NewTx(&types.DynamicFeeTx{ChainID: big.NewInt(1), Gas: tc.gas, Data: tc.data})
			raw, err := tx.MarshalBinary()
			if err != nil {
				t.Fatal(err)
			}
			for _, err := range []error{
				VerifyMainnetOsakaBody(header, types.Transactions{tx}, types.Withdrawals{}),
				VerifyMainnetRawBody(t.Context(), header, [][]byte{raw}, types.Withdrawals{}),
			} {
				if tc.want == "" && err != nil || tc.want != "" && (err == nil || err.Error() != tc.want) {
					t.Fatalf("want %q, got %v", tc.want, err)
				}
			}
		})
	}
}
