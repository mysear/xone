package evm

import (
	"os"
	"path/filepath"
	"testing"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

func TestCurveNGMainnetOracleSnapshots(t *testing.T) {
	endpoint := os.Getenv("XONE_CURVE_NG_ARCHIVE_RPC")
	if endpoint == "" {
		t.Skip("set XONE_CURVE_NG_ARCHIVE_RPC to query the pinned Ethereum block")
	}
	const apyUSD = "0x38eeb52f0771140d10c4e9a9a72349a329fe8a6a"
	const apxUSD = "0x98a878b1cd98131b271883b390f68d2c90674665"
	const reUSD = "0x5086bf358635b81d8c47c66d1c8b9e567db70c72"
	const sUSDe = "0x9d39a5de30e57443bff2a8307a4256c8797a3497"
	cases := []struct {
		name       string
		pool       config.PoolConfig
		wantRate   domain.Amount
		shareCount int
	}{
		{
			name: "apyusd-apxusd", wantRate: "1466234253527280919",
			pool: config.PoolConfig{
				ID: "0xe41be7b340f7c2eda4da1e99b42ee1b228b526b7", Protocol: "curve-stableswap-ng",
				Token0: apyUSD, Token1: apxUSD, FeeNumerator: 20_000_000, FeeDenominator: 10_000_000_000,
				MultiAsset: &config.MultiAssetConfig{
					ExpectedCodeSHA256: "0894b50f7db28887a07fb40ee810e1165d3e73b25ee67d0738ae9b111be25d5a", TokenPolicy: "standard-no-bpt",
					Tokens: []config.MultiTokenConfig{
						{Token: apyUSD, ExpectedCodeSHA256: "7fbc97f89541b45682f07b8c2c542c38a8a2055d81f64af826a535e4e05cd98a",
							CurveNGOracle: &config.CurveNGOracleConfig{Provider: "0x4756171ef30754db66885720b84c2caa70d7f53e", ProviderCodeSHA256: "633d8d937299700dc01796a227a2939c81d7866d3a9c18c2db635ad1ebff44ea", Selector: "0x2c4e722e"}},
						{Token: apxUSD, ExpectedCodeSHA256: "97a750124c8ea95913f40f4c202d6dde93bf577e48398007acded0e1a297a152"},
					},
				},
			},
		},
		{
			name: "reusd-susde", wantRate: "1116609426659472300", shareCount: 1,
			pool: config.PoolConfig{
				ID: "0x5c2ab69eb2bf12a2f4572d178687bd4660512972", Protocol: "curve-stableswap-ng",
				Token0: reUSD, Token1: sUSDe, FeeNumerator: 1_000_000, FeeDenominator: 10_000_000_000,
				MultiAsset: &config.MultiAssetConfig{
					ExpectedCodeSHA256: "92e088dbf1d7bc729aeb77f95221e49787e9f201aaca3cf74204d2747000584a", TokenPolicy: "standard-no-bpt",
					Tokens: []config.MultiTokenConfig{
						{Token: reUSD, ExpectedCodeSHA256: "935fe0a7d49a9af4886fee9a358c59bf2cd2576bbf98415958c365ec9df3c17e",
							CurveNGOracle: &config.CurveNGOracleConfig{Provider: "0x84d4eaeb10f9e57b67622f667c6c13e22fa4b2b6", ProviderCodeSHA256: "bee6a9b586b2ad387da795d58516234542cdf3959372d94a28db7fdda4e3c8f7", Selector: "0x693de592"}},
						{Token: sUSDe, ExpectedCodeSHA256: "4ef7631314ff56c84fc45b5bbff1d2ee56a6ce1746d9f494bad8939822ecb0e7",
							CurveNGErc4626: &config.CurveNGErc4626Config{UnderlyingToken: "0x4c9edd5852cd905f086c759e8383e09bff1e68b3", UnderlyingCodeSHA256: "e496966ae06cccbbab0d5b90f79b52d954778b10ecc8ea2a16f287ce602c06a6"}},
					},
				},
			},
		},
	}
	for _, test := range cases {
		t.Run(test.name, func(t *testing.T) {
			pool, evidence := curveNGMainnetQuotes(t, endpoint, test.pool)
			ng := pool.MultiAsset.CurveNG
			if pool.AdapterVersion != domain.CurveNGOracleAdapter || len(ng.OracleRates) != 1 || len(ng.Erc4626Rates) != test.shareCount || ng.OracleRates[0].ObservedRate != test.wantRate {
				t.Fatalf("unexpected rate evidence: %+v", ng)
			}
			if directory := os.Getenv("XONE_CURVE_NG_ORACLE_EVIDENCE_DIR"); directory != "" {
				if err := os.WriteFile(filepath.Join(directory, "curve_ng_oracle_"+test.name+".json"), append(evidence, '\n'), 0600); err != nil {
					t.Fatal(err)
				}
			}
		})
	}
}
