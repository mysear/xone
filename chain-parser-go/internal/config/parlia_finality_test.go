package config

import (
	"strings"
	"testing"
)

func TestParliaFinalityPolicy(t *testing.T) {
	cfg, err := Load("../../config/config-test.yaml", "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	base := cfg.Config.Chains[0]
	base.Key = "evm:56"
	base.Genesis = "0x0d21840abff46b96c84b2ac9e10e4f5cdaeb5693cb665db62a2f3b02d2d57b5b"
	base.Confirmation = "finalized"
	base.BlockIntegrity = "known-evm-native-commitments-v2"
	base.NativeProof = &NativeProofConfig{MaxBytes: 1 << 20, MaxHeaders: 16, MaxWindowBlocks: 8, MaxTransactions: 256, MaxLookahead: 16}
	for _, name := range []string{"valid", "rotation", "same_file", "chain", "genesis", "anchor", "file", "tag", "integrity"} {
		t.Run(name, func(t *testing.T) {
			chain := base
			policy := ParliaFinalityConfig{AnchorHash: "0x" + strings.Repeat("12", 32), ProofFile: "proof.ndjson"}
			switch name {
			case "rotation":
				policy.ProofFile = ""
				policy.RotationFile = "rotations.json"
			case "same_file":
				policy.RotationFile = policy.ProofFile
			case "chain":
				chain.Key = "evm:1"
			case "genesis":
				chain.Genesis = policy.AnchorHash
			case "anchor":
				policy.AnchorHash = "0x" + strings.Repeat("00", 32)
			case "file":
				policy.ProofFile = ""
			case "tag":
				chain.Confirmation = "safe"
			case "integrity":
				chain.BlockIntegrity = ""
			}
			chain.ParliaFinality = &policy
			cfg.Config.Chains[0] = chain
			err := cfg.Config.Validate("chain-parser-go")
			valid := name == "valid" || name == "rotation"
			if valid && err != nil || !valid && (err == nil || err.Error() != "CONFIG_PARLIA_FINALITY") {
				t.Fatalf("unexpected validation result: %v", err)
			}
		})
	}
}
