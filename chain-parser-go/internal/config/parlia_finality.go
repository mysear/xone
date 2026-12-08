package config

import (
	"encoding/hex"
	"path/filepath"
	"strings"
)

type ParliaFinalityConfig struct {
	AnchorHash   string `json:"anchor_hash"`
	ProofFile    string `json:"proof_file,omitempty"`
	RotationFile string `json:"rotation_file,omitempty"`
}

func (p *ParliaFinalityConfig) valid(c Chain, service string) bool {
	if service != "chain-parser-go" || c.Key != "evm:56" || c.Genesis != bnbSmartChainGenesis ||
		c.Confirmation != "finalized" || c.BlockIntegrity != "known-evm-native-commitments-v2" {
		return false
	}
	if len(p.AnchorHash) != 66 || !strings.HasPrefix(p.AnchorHash, "0x") || strings.Trim(p.AnchorHash[2:], "0") == "" {
		return false
	}
	_, err := hex.DecodeString(p.AnchorHash[2:])
	if err != nil {
		return false
	}
	if p.RotationFile == "" {
		return validParliaConfigPath(p.ProofFile)
	}
	return validParliaConfigPath(p.RotationFile) &&
		(p.ProofFile == "" || validParliaConfigPath(p.ProofFile) && p.RotationFile != p.ProofFile)
}

func validParliaConfigPath(path string) bool {
	return strings.TrimSpace(path) != "" && path != "." && filepath.Clean(path) == path
}
