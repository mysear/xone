package evm

import (
	"context"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"os"
	"testing"
	"time"

	"google.golang.org/protobuf/proto"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

func TestCurveNGMainnetErc4626Snapshot(t *testing.T) {
	endpoint := os.Getenv("XONE_CURVE_NG_ARCHIVE_RPC")
	if endpoint == "" {
		t.Skip("set XONE_CURVE_NG_ARCHIVE_RPC to query the pinned Ethereum block")
	}
	const sdai = "0x83f20f44975d03b1b09e64809b757c47f942beea"
	const susde = "0x9d39a5de30e57443bff2a8307a4256c8797a3497"
	pool := config.PoolConfig{
		ID: "0x167478921b907422f8e88b43c4af2b8bea278d3a", Protocol: "curve-stableswap-ng",
		Token0: sdai, Token1: susde, FeeNumerator: 2_000_000, FeeDenominator: 10_000_000_000,
		MultiAsset: &config.MultiAssetConfig{
			ExpectedCodeSHA256: "aac6ba25e6ab73034f5e08dac67525c9f4372554aad3d2634439670d8279462a",
			TokenPolicy:        "standard-no-bpt",
			Tokens: []config.MultiTokenConfig{
				{Token: sdai, ExpectedCodeSHA256: "4a530ac3ac752c1ccaefd94ee06610e007d4c43dc8f8a6a7504d36a3ddb84718",
					CurveNGErc4626: &config.CurveNGErc4626Config{
						UnderlyingToken: "0x6b175474e89094c44da98b954eedeac495271d0f", UnderlyingCodeSHA256: "5ce810033426a017721777f241665c27bdd4663ca8a1c27558b4b372a1731f4e",
					}},
				{Token: susde, ExpectedCodeSHA256: "4ef7631314ff56c84fc45b5bbff1d2ee56a6ce1746d9f494bad8939822ecb0e7",
					CurveNGErc4626: &config.CurveNGErc4626Config{
						UnderlyingToken: "0x4c9edd5852cd905f086c759e8383e09bff1e68b3", UnderlyingCodeSHA256: "e496966ae06cccbbab0d5b90f79b52d954778b10ecc8ea2a16f287ce602c06a6",
					}},
			},
		},
	}
	snapshot, evidence := curveNGMainnetQuotes(t, endpoint, pool)
	if snapshot.AdapterVersion != domain.CurveNGErc4626Adapter || len(snapshot.MultiAsset.CurveNG.Erc4626Rates) != 2 {
		t.Fatalf("expected two ERC4626 share rates, got %s", snapshot.AdapterVersion)
	}
	if destination := os.Getenv("XONE_CURVE_NG_EVIDENCE_OUTPUT"); destination != "" {
		if err := os.WriteFile(destination, append(evidence, '\n'), 0600); err != nil {
			t.Fatal(err)
		}
	}
	if destination := os.Getenv("XONE_CURVE_NG_POOL_CONFIG_OUTPUT"); destination != "" {
		encoded, err := json.MarshalIndent(pool, "", "  ")
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(destination, append(encoded, '\n'), 0600); err != nil {
			t.Fatal(err)
		}
	}
}

func curveNGMainnetQuotes(t *testing.T, endpoint string, pool config.PoolConfig) (domain.Pool, []byte) {
	t.Helper()
	const number = 26520230
	const blockHash = "0x90baaf64801df21ddbd23ac8181dea6efc92824b9430e200438d15b5e463f28c"
	ctx, cancel := context.WithTimeout(context.Background(), 45*time.Second)
	defer cancel()
	a := Adapter{Client: rpc.New([]string{endpoint}, 40*time.Second, 16<<20),
		Chain: config.Chain{Key: "evm:1", Pools: []config.PoolConfig{pool}}}
	block, pools, err := a.ReadState(ctx, fmt.Sprintf("0x%x", number), false)
	if err != nil || block.Hash != blockHash || len(pools) != 1 {
		t.Fatalf("mainnet source block %s: %v", block.Hash, err)
	}
	got := pools[0]
	wire := curveNGMainnetWire(t, block, pools, 1)
	type quote struct {
		Sell string        `json:"sell"`
		Buy  string        `json:"buy"`
		In   domain.Amount `json:"amount_in"`
		Out  domain.Amount `json:"amount_out"`
	}
	var quotes []quote
	anchor := map[string]any{"blockHash": blockHash, "requireCanonical": true}
	for i, sell := range got.MultiAsset.Assets {
		j := 1 - i
		for _, input := range []domain.Amount{"1", "1000000000000000000", "100000000000000000000", "10000000000000000000000"} {
			data := singletonSelector("get_dy(int128,int128,uint256)") + fmt.Sprintf("%064x%064x%064x", i, j, input.Big())
			raw, err := a.stableCall(ctx, pool.ID, data, anchor, 1)
			if err != nil {
				t.Fatal(err)
			}
			output, err := domain.AmountFromBytes(raw)
			if err != nil {
				t.Fatal(err)
			}
			quotes = append(quotes, quote{sell.Token, got.MultiAsset.Assets[j].Token, input, output})
		}
	}
	evidence, err := json.MarshalIndent(struct {
		ProtobufHex string  `json:"protobuf_hex"`
		Quotes      []quote `json:"quotes"`
	}{wire, quotes}, "", "  ")
	if err != nil {
		t.Fatal(err)
	}
	t.Logf("block %d, %d checked quotes", block.Number, len(quotes))
	return got, evidence
}

func curveNGMainnetWire(t *testing.T, block domain.BlockRef, pools []domain.Pool, sequence uint64) string {
	t.Helper()
	snapshot, err := domain.NewCurrentStateBaseline(block, pools, "chain-parser-go", 1, block.Number-1)
	if err != nil {
		t.Fatal(err)
	}
	snapshot.Reference.WriterEpoch = 1
	snapshot.Reference.OnlineGeneration = sequence
	snapshot.Reference.JournalSeq = sequence
	message, err := domain.SnapshotToProto(snapshot)
	if err != nil {
		t.Fatal(err)
	}
	wire, err := proto.MarshalOptions{Deterministic: true}.Marshal(message)
	if err != nil {
		t.Fatal(err)
	}
	return hex.EncodeToString(wire)
}
