package config

import (
	"encoding/json"
	"strings"
	"testing"

	"xone/chain-parser-go/internal/domain"
)

func TestUniswapV2StateProofRequiresOfficialEthereumScope(t *testing.T) {
	loaded, err := Load("../../config/config-test.yaml", "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	c := loaded.Config
	chain := &c.Chains[0]
	chain.Key = "evm:1"
	chain.Genesis = officialV3Deployments[chain.Key].Genesis
	chain.BlockIntegrity = "known-evm-native-commitments-v2"
	chain.NativeProof = &NativeProofConfig{MaxBytes: 16 << 20, MaxHeaders: 64, MaxWindowBlocks: 16, MaxTransactions: 4096, MaxLookahead: 32}
	chain.UniswapV2StateProof = true
	chain.Pools = []PoolConfig{{ID: "0x" + strings.Repeat("3", 40), Protocol: "uniswap-v2", Token0: "0x" + strings.Repeat("1", 40), Token1: "0x" + strings.Repeat("2", 40), FeeNumerator: 3, FeeDenominator: 1000,
		V2: &V2PoolConfig{ExpectedFactory: EthereumUniswapV2Factory, ExpectedCodeSHA256: domain.V2CompletePairCodeSHA256}}}
	if err := c.Validate("chain-parser-go"); err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct {
		name   string
		change func(*Chain)
	}{
		{"wrong genesis", func(ch *Chain) { ch.Genesis = "0x" + strings.Repeat("1", 64) }},
		{"legacy block", func(ch *Chain) { ch.BlockIntegrity = "" }},
		{"unbound pool", func(ch *Chain) { ch.Pools[0].V2 = nil }},
		{"incorrect fee", func(ch *Chain) { ch.Pools[0].FeeNumerator = 2 }},
	} {
		t.Run(tc.name, func(t *testing.T) {
			candidate := *chain
			candidate.Pools = append([]PoolConfig(nil), chain.Pools...)
			tc.change(&candidate)
			mutated := c
			mutated.Chains = []Chain{candidate}
			if err := mutated.Validate("chain-parser-go"); err == nil || err.Error() != "CONFIG_UNISWAP_V2_STATE_PROOF" {
				t.Fatal(err)
			}
		})
	}
}

func TestUniswapV3StateProofRequiresPinnedOfficialFactoryAndNativeScope(t *testing.T) {
	loaded, err := Load("../../config/config-test.yaml", "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	c := loaded.Config
	chain := &c.Chains[0]
	chain.Key = "evm:1"
	official := officialV3Deployments[chain.Key]
	chain.Genesis = official.Genesis
	chain.BlockIntegrity = "known-evm-native-commitments-v2"
	chain.NativeProof = &NativeProofConfig{MaxBytes: 16 << 20, MaxHeaders: 64, MaxWindowBlocks: 16, MaxTransactions: 4096, MaxLookahead: 32}
	chain.UniswapV3StateProof = true
	pool := PoolConfig{ID: "0x" + strings.Repeat("3", 40), Protocol: "uniswap-v3", Token0: "0x" + strings.Repeat("1", 40), Token1: "0x" + strings.Repeat("2", 40), FeeNumerator: 3000, FeeDenominator: 1000000}
	pool.V3 = &V3PoolConfig{ExpectedFactory: official.Factory, ExpectedFactoryCodeSHA256: official.FactoryCodeSHA256, ExpectedCodeSHA256: strings.Repeat("a", 64), MaxInitializedTicks: 256, MaxSteps: 512}
	chain.Pools = []PoolConfig{pool}
	if err = c.Validate("chain-parser-go"); err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct {
		name   string
		change func(*Chain)
	}{
		{"unbound factory code", func(ch *Chain) { ch.Pools[0].V3.ExpectedFactoryCodeSHA256 = "" }},
		{"other genesis", func(ch *Chain) { ch.Genesis = "0x" + strings.Repeat("1", 64) }},
		{"legacy head", func(ch *Chain) { ch.BlockIntegrity = "" }},
		{"indirect pool", func(ch *Chain) { ch.Pools[0].V3.ExpectedImplementation = pool.ID }},
	} {
		t.Run(tc.name, func(t *testing.T) {
			candidate := *chain
			v3 := *pool.V3
			candidate.Pools = []PoolConfig{pool}
			candidate.Pools[0].V3 = &v3
			tc.change(&candidate)
			mutated := c
			mutated.Chains = []Chain{candidate}
			if err := mutated.Validate("chain-parser-go"); err == nil || err.Error() != "CONFIG_UNISWAP_V3_STATE_PROOF" {
				t.Fatal(err)
			}
		})
	}
}

func TestPancakeV2StateProofRequiresOfficialBNBScope(t *testing.T) {
	loaded, err := Load("../../config/config-test.yaml", "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	c := loaded.Config
	chain := &c.Chains[0]
	chain.Key = "evm:56"
	chain.Genesis = bnbSmartChainGenesis
	chain.BlockIntegrity = "known-evm-native-commitments-v2"
	chain.NativeProof = &NativeProofConfig{MaxBytes: 16 << 20, MaxHeaders: 64, MaxWindowBlocks: 16, MaxTransactions: 4096, MaxLookahead: 32}
	chain.PancakeV2StateProof = true
	chain.Pools = []PoolConfig{{ID: "0x" + strings.Repeat("3", 40), Protocol: "pancake-v2",
		Token0: "0x" + strings.Repeat("1", 40), Token1: "0x" + strings.Repeat("2", 40), FeeNumerator: 25, FeeDenominator: 10000,
		V2: &V2PoolConfig{ExpectedFactory: BNBSmartChainPancakeV2Factory, ExpectedCodeSHA256: PancakeV2PairCodeSHA256}}}
	if err := c.Validate("chain-parser-go"); err != nil {
		t.Fatal(err)
	}
	if chain.PancakeV2SwapState {
		t.Fatal("swap state must be opt-in")
	}
	chain.PancakeV2SwapState = true
	chain.PancakeV2StateProof = false
	if err := c.Validate("chain-parser-go"); err == nil || err.Error() != "CONFIG_PANCAKE_V2_SWAP_STATE" {
		t.Fatal("allowed swap state without proofs", err)
	}
	chain.PancakeV2StateProof = true
	if err := c.Validate("chain-parser-go"); err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct {
		name   string
		change func(*Chain)
	}{
		{"wrong chain", func(ch *Chain) { ch.Key = "evm:1" }},
		{"legacy body", func(ch *Chain) { ch.BlockIntegrity = "" }},
		{"wrong runtime", func(ch *Chain) { ch.Pools[0].V2.ExpectedCodeSHA256 = domain.V2CompletePairCodeSHA256 }},
		{"wrong fee", func(ch *Chain) { ch.Pools[0].FeeNumerator = 30 }},
		{"wrong dynamic factory", func(ch *Chain) {
			ch.DynamicCatalog = &DynamicCatalogConfig{Sources: []FactoryDeployment{{Version: "pancake-v2", Address: EthereumUniswapV2Factory,
				FactoryCodeSHA256: PancakeV2FactoryCodeSHA256, PoolCodeSHA256: PancakeV2PairCodeSHA256}}}
		}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			candidate := *chain
			v2 := *chain.Pools[0].V2
			candidate.Pools = append([]PoolConfig(nil), chain.Pools...)
			candidate.Pools[0].V2 = &v2
			tc.change(&candidate)
			if candidate.validPancakeV2StateProof() {
				t.Fatal("contradictory state scope was accepted")
			}
		})
	}
}

func TestUniswapV3JournalRequiresSupportedNativeChain(t *testing.T) {
	loaded, err := Load("../../config/config-test.yaml", "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	c := loaded.Config
	chain := &c.Chains[0]
	chain.UniswapV3Journal = true
	chain.NativeProof = &NativeProofConfig{MaxBytes: 16 << 20, MaxHeaders: 64, MaxWindowBlocks: 16, MaxTransactions: 4096, MaxLookahead: 32}
	const native = "known-evm-native-commitments-v2"
	for _, tc := range []struct{ chain, integrity, wantError string }{
		{chain: "evm:1", integrity: native},
		{chain: "evm:137", integrity: native},
		{chain: "evm:43114", integrity: native, wantError: "CONFIG_UNISWAP_V3_JOURNAL"},
		{chain: "evm:56", integrity: native, wantError: "CONFIG_UNISWAP_V3_JOURNAL"},
		{chain: "evm:1", integrity: "ethereum-header-transactions-v1", wantError: "CONFIG_UNISWAP_V3_JOURNAL"},
	} {
		chain.Key, chain.BlockIntegrity = tc.chain, tc.integrity
		err := c.Validate("chain-parser-go")
		if (err == nil && tc.wantError != "") || (err != nil && err.Error() != tc.wantError) {
			t.Errorf("chain=%s integrity=%s got=%v want=%q", tc.chain, tc.integrity, err, tc.wantError)
		}
	}
}

func TestOPStackSwapJournalRequiresBaseOrOptimismWithNativeCommitments(t *testing.T) {
	loaded, err := Load("../../config/config-test.yaml", "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	c := loaded.Config
	chain := &c.Chains[0]
	chain.OPStackSwapJournal = true
	chain.NativeProof = &NativeProofConfig{MaxBytes: 16 << 20, MaxHeaders: 64, MaxWindowBlocks: 16, MaxTransactions: 4096, MaxLookahead: 32}
	const native = "known-evm-native-commitments-v2"
	for _, tc := range []struct{ chain, integrity, wantError string }{
		{chain: "evm:10", integrity: native},
		{chain: "evm:8453", integrity: native},
		{chain: "evm:1", integrity: native, wantError: "CONFIG_OP_STACK_SWAP_JOURNAL"},
		{chain: "evm:10", integrity: "", wantError: "CONFIG_OP_STACK_SWAP_JOURNAL"},
	} {
		chain.Key, chain.BlockIntegrity = tc.chain, tc.integrity
		err := c.Validate("chain-parser-go")
		if (err == nil && tc.wantError != "") || (err != nil && err.Error() != tc.wantError) {
			t.Errorf("chain=%s integrity=%s got=%v want=%q", tc.chain, tc.integrity, err, tc.wantError)
		}
	}
}

func TestSlipstreamJournalRequiresNativeBaseChain(t *testing.T) {
	loaded, err := Load("../../config/config-test.yaml", "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	c := loaded.Config
	chain := &c.Chains[0]
	chain.SlipstreamJournal = true
	chain.NativeProof = &NativeProofConfig{MaxBytes: 16 << 20, MaxHeaders: 64, MaxWindowBlocks: 16, MaxTransactions: 4096, MaxLookahead: 32}
	chain.Key, chain.BlockIntegrity = "evm:8453", "known-evm-native-commitments-v2"
	if err := c.Validate("chain-parser-go"); err != nil {
		t.Fatal(err)
	}
	chain.Key = "evm:10"
	if err := c.Validate("chain-parser-go"); err == nil || err.Error() != "CONFIG_SLIPSTREAM_JOURNAL" {
		t.Fatalf("wrong chain was not rejected: %v", err)
	}
	chain.Key, chain.BlockIntegrity = "evm:8453", ""
	if err := c.Validate("chain-parser-go"); err == nil || err.Error() != "CONFIG_SLIPSTREAM_JOURNAL" {
		t.Fatalf("chain without native commitments was not rejected: %v", err)
	}
}

func TestSushiV2JournalRequiresNativeArbitrum(t *testing.T) {
	loaded, err := Load("../../config/config-test.yaml", "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	c := loaded.Config
	chain := &c.Chains[0]
	chain.SushiV2Journal = true
	chain.NativeProof = &NativeProofConfig{MaxBytes: 16 << 20, MaxHeaders: 64, MaxWindowBlocks: 16, MaxTransactions: 4096, MaxLookahead: 32}
	chain.Key, chain.BlockIntegrity = "evm:42161", "known-evm-native-commitments-v2"
	if err := c.Validate("chain-parser-go"); err != nil {
		t.Fatal(err)
	}
	chain.Key = "evm:137"
	if err := c.Validate("chain-parser-go"); err == nil || err.Error() != "CONFIG_SUSHISWAP_V2_JOURNAL" {
		t.Fatalf("wrong chain: %v", err)
	}
	chain.Key, chain.BlockIntegrity = "evm:42161", ""
	if err := c.Validate("chain-parser-go"); err == nil || err.Error() != "CONFIG_SUSHISWAP_V2_JOURNAL" {
		t.Fatalf("missing native commitments: %v", err)
	}
}

func TestLFJV21JournalRequiresFinalizedNativeAvalanche(t *testing.T) {
	loaded, err := Load("../../config/config-test.yaml", "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	c := loaded.Config
	chain := &c.Chains[0]
	chain.LfjV21Journal = true
	chain.NativeProof = &NativeProofConfig{MaxBytes: 16 << 20, MaxHeaders: 64, MaxWindowBlocks: 16, MaxTransactions: 4096, MaxLookahead: 32}
	const native = "known-evm-native-commitments-v2"
	for _, tc := range []struct{ chain, integrity, confirmation, wantError string }{
		{"evm:43114", native, "finalized", ""},
		{"evm:8453", native, "finalized", "CONFIG_LFJ_V21_JOURNAL"},
		{"evm:43114", "", "finalized", "CONFIG_LFJ_V21_JOURNAL"},
		{"evm:43114", native, "safe", "CONFIG_LFJ_V21_JOURNAL"},
	} {
		chain.Key, chain.BlockIntegrity, chain.Confirmation = tc.chain, tc.integrity, tc.confirmation
		err := c.Validate("chain-parser-go")
		if (err == nil && tc.wantError != "") || (err != nil && err.Error() != tc.wantError) {
			t.Errorf("chain=%s integrity=%s confirmation=%s got=%v want=%q", tc.chain, tc.integrity, tc.confirmation, err, tc.wantError)
		}
	}
}

func TestNativeProofConfigurationRequiresKnownChainAndFiniteExplicitLimits(t *testing.T) {
	loaded, err := Load("../../config/config-test.yaml", "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	valid := map[string]any{"max_bytes": 16 << 20, "max_headers": 64, "max_window_blocks": 16, "max_transactions": 4096, "max_lookahead": 32}
	check := func(t *testing.T, key, profile string, proof any, want bool) {
		t.Helper()
		c := loaded.Config
		c.Chains = append([]Chain(nil), c.Chains...)
		c.Chains[0].Key = key
		raw, _ := json.Marshal(map[string]any{"block_integrity": profile, "native_proof": proof})
		if err := json.Unmarshal(raw, &c.Chains[0]); err != nil {
			t.Fatal(err)
		}
		if err := c.Validate("chain-parser-go"); (err == nil) != want {
			t.Fatalf("chain=%s profile=%s proof=%v want=%v error=%v", key, profile, proof, want, err)
		}
	}
	for _, key := range []string{"evm:1", "evm:10", "evm:56", "evm:8453", "evm:137", "evm:42161", "evm:43114"} {
		t.Run(key, func(t *testing.T) { check(t, key, "known-evm-native-commitments-v2", valid, true) })
	}
	check(t, "evm:31337", "known-evm-native-commitments-v2", valid, false)
	check(t, "evm:1", "known-evm-native-commitments-v2", nil, false)
	check(t, "evm:1", "ethereum-header-transactions-v1", valid, false)
	check(t, "evm:1", "", valid, false)
	for field, bad := range map[string]int{"max_bytes": 65 << 20, "max_headers": 513, "max_window_blocks": 129, "max_transactions": 100001, "max_lookahead": 513} {
		for _, value := range []int{0, bad} {
			copy := make(map[string]any, len(valid))
			for key, v := range valid {
				copy[key] = v
			}
			copy[field] = value
			check(t, "evm:43114", "known-evm-native-commitments-v2", copy, false)
		}
	}
}
