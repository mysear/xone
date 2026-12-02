package config

import (
	"encoding/json"
	"os"
	"strings"
	"testing"

	"xone/chain-parser-go/internal/domain"
)

func TestLfjDiscoveryAcceptsVerifiedFactoryImplementations(t *testing.T) {
	const tokenX = "0x152b9d0fdc40c096757f570a51e494bd4b943e50"
	const tokenY = "0x9702230a8ea53601f5cd2dc00fdbc13d4df4a8c7"
	const poolID = "0x5ff7173aaa1eb7384eb44f467aba5eadd9c2b0bc"
	source := FactoryDeployment{
		Address:           "0x8e42f2f4101563bf679975178e880fd87d3efd4e",
		Version:           domain.LfjProtocol,
		FactoryCodeSHA256: "229e8c0acf88aedd83d54f83ab3f88600a103dc82f00f4b7e6a4989379a023b6",
		MaxSteps:          8192,
		Lfj: &LfjDiscoveryConfig{MaxBins: 4096, TokenCodeSHA256: map[string]string{
			tokenX: "04c21a87869e6bb763c7295c707de253b07065ff13d659aeff5df235b3c1147b",
			tokenY: "f493237b9d26fcb9d47fc3685d30e1e17c8302b5d84071394e77642cfa14cfcb",
		}},
	}
	source.PoolImplementation = lfjV21AvalancheImplementation
	source.PoolImplementationCodeSHA256 = lfjV21AvalancheImplementationDigest
	if !source.validLfjDiscovery("evm:43114") {
		t.Fatal("original implementation rejected")
	}
	source.Lfj.BinReadTree = true
	if source.validLfjDiscovery("evm:43114") {
		t.Fatal("indexed reads without multicall were admitted")
	}
	source.Lfj.BinReadMulticall = true
	indexed, ok := source.LfjPool(poolID, tokenX, tokenY, 50)
	if !source.validLfjDiscovery("evm:43114") || !ok || !indexed.Lfj.BinReadTree {
		t.Fatal("indexed reads did not survive factory admission")
	}
	if indexed.validateLfj("evm:8453") {
		t.Fatal("indexed Avalanche layout admitted on another chain")
	}
	source.PoolImplementation = "0x3e30fdae04c08fc20fa2fe0cf55c95d99a9c2d8f"
	if source.validLfjDiscovery("evm:43114") {
		t.Fatal("old digest accepted for rotated implementation")
	}
	source.PoolImplementationCodeSHA256 = "1a2aedfcc079df9cf6a43e9754a0d51725b0e22503e4350c9251643df292aa68"
	if source.validLfjDiscovery("evm:43114") {
		t.Fatal("indexed layout accepted on an unqualified implementation")
	}
	source.Lfj.BinReadTree = false
	if !source.validLfjDiscovery("evm:43114") {
		t.Fatal("rotated implementation rejected")
	}
	pool, ok := source.LfjPool(poolID, tokenX, tokenY, 50)
	if !ok || pool.Lfj.ExpectedCodeSHA256 != "10edb7e38ba5787256f081e9d2ee67d28a94b52b88bae51384278fb1eaca0213" {
		t.Fatal("rotated implementation did not produce the on-chain clone digest")
	}
}

func TestLfjConfigIsCompleteBoundedAndIndependent(t *testing.T) {
	raw, e := os.ReadFile("../../test/contracts/lfj-v21-state.json")
	if e != nil {
		t.Fatal(e)
	}
	var data struct {
		Cases []struct {
			Config json.RawMessage `json:"config"`
		} `json:"cases"`
	}
	if e = json.Unmarshal(raw, &data); e != nil {
		t.Fatal(e)
	}
	cfg, e := Load("../../config/config-test.yaml", "chain-parser-go")
	if e != nil {
		t.Fatal(e)
	}
	if len(data.Cases) != 96 {
		t.Fatal("incomplete LFJ config corpus")
	}
	for _, c := range data.Cases {
		var p PoolConfig
		if e = json.Unmarshal(c.Config, &p); e != nil {
			t.Fatal(e)
		}
		cfg.Config.Chains[0].Pools = []PoolConfig{p}
		if e = cfg.Config.Validate("chain-parser-go"); e != nil {
			t.Fatal(e)
		}
	}
	for bad := 0; bad < 15; bad++ {
		var p PoolConfig
		if e = json.Unmarshal(data.Cases[0].Config, &p); e != nil {
			t.Fatal(e)
		}
		switch bad {
		case 0:
			p.Lfj = nil
		case 1:
			p.Lfj.TokenPolicy = "unknown-extensions"
		case 2:
			p.Lfj.BinStep = 0
		case 3:
			p.Lfj.MaxBins = 0
		case 4:
			p.Lfj.MaxSteps = 0
		case 5:
			p.Lfj.ExpectedImplementation = p.ID
		case 6:
			p.Lfj.ExpectedToken0CodeSHA256 = ""
		case 7:
			p.Protocol = "uniswap-v2"
		case 8:
			p.V2 = &V2PoolConfig{ExpectedFactory: "0x" + strings.Repeat("1", 40), ExpectedCodeSHA256: strings.Repeat("a", 64)}
		case 9:
			p.Lfj.MaxBins = 4097
		case 10:
			p.Lfj.MaxSteps = 8193
		case 11:
			p.FeeNumerator = 1
		case 12:
			p.FeeDenominator = 1000000
		case 13:
			p.Lfj.ExpectedFactory = p.Token0
		case 14:
			p.Accounts = []string{p.Token0}
		}
		cfg.Config.Chains[0].Pools = []PoolConfig{p}
		if cfg.Config.Validate("chain-parser-go") == nil {
			t.Fatal("invalid LFJ config accepted", bad)
		}
	}
}
