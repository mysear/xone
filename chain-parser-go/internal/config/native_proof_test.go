package config

import (
	"encoding/json"
	"testing"
)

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
