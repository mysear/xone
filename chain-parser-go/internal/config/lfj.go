package config

import (
	"crypto/sha256"
	"encoding/hex"
	"strings"

	"xone/chain-parser-go/internal/domain"
)

const lfjV21AvalancheImplementation = "0xee5a90098b270596ec35d637b30d908c862c86df"
const lfjV21AvalancheImplementationDigest = "4aee3bec3110018e4fcfb94dff0855577520c1a4d18a03ac5aeade434368d55c"
const lfjV21AvalancheFactory = "0x8e42f2f4101563bf679975178e880fd87d3efd4e"
const lfjV21AvalancheFactoryDigest = "229e8c0acf88aedd83d54f83ab3f88600a103dc82f00f4b7e6a4989379a023b6"
const avalancheGenesis = "0x31ced5b9beb7f8782b014660da0cb18cc409f121f408186886e1ca3e8eeca96b"

type LfjDiscoveryConfig struct {
	TokenCodeSHA256  map[string]string `json:"token_code_sha256"`
	MaxBins          uint32            `json:"max_bins"`
	BinReadMulticall bool              `json:"bin_read_multicall,omitempty"`
	BinReadTree      bool              `json:"bin_read_tree,omitempty"`
}

func (s FactoryDeployment) validLfjDiscovery(chain string) bool {
	d := s.Lfj
	if chain != "evm:43114" || s.Version != domain.LfjProtocol || d == nil ||
		s.PoolTemplate != nil || s.Address != lfjV21AvalancheFactory ||
		s.FactoryCodeSHA256 != lfjV21AvalancheFactoryDigest ||
		len(d.TokenCodeSHA256) < 2 || len(d.TokenCodeSHA256) > 4096 || d.MaxBins == 0 || d.MaxBins > 4096 {
		return false
	}
	if lfjV21AvalancheDeploymentHeight(s.PoolImplementation, s.PoolImplementationCodeSHA256) == 0 ||
		d.BinReadTree && !lfjBinTreeSupported(chain, d.BinReadMulticall, s.PoolImplementation, s.PoolImplementationCodeSHA256) {
		return false
	}
	for token, digest := range d.TokenCodeSHA256 {
		if !catalogHex(token, 20, true) || !catalogHex(digest, 32, false) || token == s.Address || token == s.PoolImplementation {
			return false
		}
	}
	return true
}

func lfjV21AvalancheDeploymentHeight(implementation, digest string) uint64 {
	switch {
	case implementation == lfjV21AvalancheImplementation && digest == lfjV21AvalancheImplementationDigest:
		return 28371398
	case implementation == "0x3e30fdae04c08fc20fa2fe0cf55c95d99a9c2d8f" &&
		digest == "1a2aedfcc079df9cf6a43e9754a0d51725b0e22503e4350c9251643df292aa68":
		return 30356497
	default:
		return 0
	}
}

// LFJV21ProofDeployment returns the first block for the reviewed clone
// implementation and the original factory on the canonical Avalanche chain.
func (c Chain) LFJV21ProofDeployment(p PoolConfig) (uint64, bool) {
	v := p.Lfj
	if c.Key != "evm:43114" || c.Genesis != avalancheGenesis || c.BlockIntegrity != "known-evm-native-commitments-v2" ||
		c.NativeProof == nil || !p.validateLfj(c.Key) || v.ExpectedFactory != lfjV21AvalancheFactory ||
		v.ExpectedFactoryCodeSHA256 != lfjV21AvalancheFactoryDigest {
		return 0, false
	}
	height := lfjV21AvalancheDeploymentHeight(v.ExpectedImplementation, v.ExpectedImplementationCodeSHA256)
	return height, height != 0
}

func (c Chain) validLFJV21StateProof() bool {
	if c.Key != "evm:43114" || c.Genesis != avalancheGenesis || c.BlockIntegrity != "known-evm-native-commitments-v2" || c.NativeProof == nil {
		return false
	}
	for _, p := range c.Pools {
		if p.Protocol == domain.LfjProtocol {
			if _, ok := c.LFJV21ProofDeployment(p); !ok {
				return false
			}
		}
	}
	return true
}

func (s FactoryDeployment) LfjPool(id, tokenX, tokenY string, binStep uint32) (PoolConfig, bool) {
	d := s.Lfj
	if d == nil || !s.AllowsTokens(tokenX, tokenY) {
		return PoolConfig{}, false
	}
	runtime, err := domain.LfjCloneRuntime(s.PoolImplementation, tokenX, tokenY, binStep)
	if err != nil {
		return PoolConfig{}, false
	}
	digest := sha256.Sum256(runtime)
	codeHash := hex.EncodeToString(digest[:])
	if s.PoolCodeSHA256 != "" && s.PoolCodeSHA256 != codeHash {
		return PoolConfig{}, false
	}
	pool := PoolConfig{ID: id, Protocol: domain.LfjProtocol, Token0: tokenX, Token1: tokenY, FeeDenominator: 1000000000000000000,
		Lfj: &LfjConfig{
			ExpectedCodeSHA256: codeHash, ExpectedImplementation: s.PoolImplementation,
			ExpectedImplementationCodeSHA256: s.PoolImplementationCodeSHA256,
			ExpectedFactory:                  s.Address, ExpectedFactoryCodeSHA256: s.FactoryCodeSHA256,
			ExpectedToken0CodeSHA256: d.TokenCodeSHA256[tokenX], ExpectedToken1CodeSHA256: d.TokenCodeSHA256[tokenY],
			BinStep: binStep, TokenPolicy: "standard", MaxBins: d.MaxBins, MaxSteps: s.MaxSteps,
			ParallelBinTraversal: true,
			BinReadMulticall:     d.BinReadMulticall,
			BinReadTree:          d.BinReadTree,
		}}
	return pool, pool.validateLfj("evm:43114")
}

type LfjConfig struct {
	ParallelBinTraversal             bool   `json:"parallel_bin_traversal,omitempty"`
	BinReadMulticall                 bool   `json:"bin_read_multicall,omitempty"`
	BinReadTree                      bool   `json:"bin_read_tree,omitempty"`
	ExpectedCodeSHA256               string `json:"expected_code_sha256"`
	ExpectedImplementation           string `json:"expected_implementation"`
	ExpectedImplementationCodeSHA256 string `json:"expected_implementation_code_sha256"`
	ExpectedFactory                  string `json:"expected_factory"`
	ExpectedFactoryCodeSHA256        string `json:"expected_factory_code_sha256"`
	ExpectedToken0CodeSHA256         string `json:"expected_token0_code_sha256"`
	ExpectedToken1CodeSHA256         string `json:"expected_token1_code_sha256"`
	BinStep                          uint32 `json:"bin_step"`
	TokenPolicy                      string `json:"token_policy"`
	MaxBins                          uint32 `json:"max_bins"`
	MaxSteps                         uint32 `json:"max_steps"`
}

// The indexed reader uses the storage layout of this deployed implementation.
func (v LfjConfig) SupportsBinTree(chain string) bool {
	return lfjBinTreeSupported(chain, v.BinReadMulticall, v.ExpectedImplementation, v.ExpectedImplementationCodeSHA256)
}

func lfjBinTreeSupported(chain string, multicall bool, implementation, digest string) bool {
	return chain == "evm:43114" && multicall && implementation == lfjV21AvalancheImplementation && digest == lfjV21AvalancheImplementationDigest
}

func (p PoolConfig) validateLfj(chain string) bool {
	v := p.Lfj
	if v == nil || p.Protocol != domain.LfjProtocol || !strings.HasPrefix(chain, "evm:") || domain.ValidateChain(chain) != nil || p.ProgramID != "" || len(p.Accounts) != 0 || p.FeeNumerator != 0 || p.FeeDenominator != 1000000000000000000 || v.TokenPolicy != "standard" || v.BinStep == 0 || v.BinStep > 65535 || v.MaxBins == 0 || v.MaxBins > 4096 || v.MaxSteps == 0 || v.MaxSteps > 8192 {
		return false
	}
	if v.BinReadMulticall && (chain != "evm:43114" || !v.ParallelBinTraversal) {
		return false
	}
	if v.BinReadTree && !v.SupportsBinTree(chain) {
		return false
	}
	for _, present := range []bool{p.InfinityBin != nil, p.SlipstreamContext != nil || p.SingletonAdvanced != nil, p.MultiAsset != nil, p.Weighted != nil, p.RaydiumCLMM != nil, p.OrcaWhirlpool != nil, p.RaydiumCPMM != nil, p.SingletonCL != nil, p.Stable != nil, p.V2 != nil, p.V3 != nil} {
		if present {
			return false
		}
	}
	seen := map[string]bool{}
	for _, a := range []string{p.ID, p.Token0, p.Token1, v.ExpectedImplementation, v.ExpectedFactory} {
		if domain.ValidateEVMAddress(a) != nil || a == domain.SingletonZeroAddress || seen[a] {
			return false
		}
		seen[a] = true
	}
	for _, d := range []string{v.ExpectedCodeSHA256, v.ExpectedImplementationCodeSHA256, v.ExpectedFactoryCodeSHA256, v.ExpectedToken0CodeSHA256, v.ExpectedToken1CodeSHA256} {
		if domain.ValidateEVMIdentity(p.ID, d) != nil {
			return false
		}
	}
	return true
}
