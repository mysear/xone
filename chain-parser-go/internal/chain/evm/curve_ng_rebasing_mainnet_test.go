package evm

import (
	"os"
	"path/filepath"
	"testing"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

func curveNGMainnetLinkPool() config.PoolConfig {
	const link = "0x514910771af9ca656af840dff83e8264ecf986ca"
	const stLINK = "0xb8b295df2cd735b15be5eb419517aa626fc43cd5"
	return config.PoolConfig{
		ID: "0x7e13876b92f1a62c599c231f783f682e96b91761", Protocol: "curve-stableswap-ng",
		Token0: link, Token1: stLINK, FeeNumerator: 1_000_000, FeeDenominator: 10_000_000_000,
		MultiAsset: &config.MultiAssetConfig{
			ExpectedCodeSHA256: "85d01b5aa9a382c4460c3e99097454f08e624ee2fd2a451b70b67d6054682c92", TokenPolicy: "standard-no-bpt",
			Tokens: []config.MultiTokenConfig{
				{Token: link, ExpectedCodeSHA256: "9792a60e149086e16264936114044e08b07981f87f64293339df5cd659e92a29"},
				{Token: stLINK, ExpectedCodeSHA256: "3cc5e539eb61133fec38655ae3f55d8e1f944fce2cbc02e151972cf9c9880545", CurveNGRebasing: true},
			},
		},
	}
}

func TestCurveNGMainnetRebasingSnapshot(t *testing.T) {
	endpoint := os.Getenv("XONE_CURVE_NG_ARCHIVE_RPC")
	if endpoint == "" {
		t.Skip("set XONE_CURVE_NG_ARCHIVE_RPC to query the pinned Ethereum block")
	}
	pool, evidence := curveNGMainnetQuotes(t, endpoint, curveNGMainnetLinkPool())
	ng := pool.MultiAsset.CurveNG
	if pool.AdapterVersion != domain.CurveNGStLinkAdapter || len(ng.RebasingTokenIndices) != 1 || ng.RebasingTokenIndices[0] != 1 ||
		len(ng.LiveBalances) != 2 || ng.StLinkShares == nil {
		t.Fatalf("unexpected rebasing balance evidence: %+v", ng)
	}
	if directory := os.Getenv("XONE_CURVE_NG_REBASING_EVIDENCE_DIR"); directory != "" {
		if err := os.WriteFile(filepath.Join(directory, "curve_ng_rebasing_link-stlink.json"), append(evidence, '\n'), 0600); err != nil {
			t.Fatal(err)
		}
	}
}
