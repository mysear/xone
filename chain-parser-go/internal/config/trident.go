package config

import (
	"strings"
	"xone/chain-parser-go/internal/domain"
)

type TridentConfig struct {
	ExpectedPoolCodeSHA256  string                            `json:"expected_pool_code_sha256"`
	Factory                 domain.TridentContractIdentity    `json:"factory"`
	MasterDeployer          domain.TridentContractIdentity    `json:"master_deployer"`
	BentoBox                domain.TridentContractIdentity    `json:"bento_box"`
	TokenImplementations    []*domain.TridentContractIdentity `json:"token_implementations,omitempty"`
	ExpectedTokenCodeSHA256 []string                          `json:"expected_token_code_sha256"`
	TokenPolicy             string                            `json:"token_policy"`
	TWAP                    *bool                             `json:"twap"`
}

func (p PoolConfig) validateTrident(chain string) bool {
	v := p.TridentConstantProduct
	if v == nil || !strings.HasPrefix(chain, "evm:") || v.TokenPolicy != "standard" || v.TWAP == nil || len(v.ExpectedTokenCodeSHA256) != 2 ||
		p.Token0 >= p.Token1 || p.FeeDenominator != domain.TridentFeeDenominator || p.FeeNumerator > domain.TridentFeeDenominator ||
		p.ProgramID != "" || len(p.Accounts) != 0 || p.InfinityBin != nil || p.SingletonAdvanced != nil || p.Lfj != nil ||
		p.PancakeBscLm != nil || p.PancakeLm != nil || p.SlipstreamContext != nil || p.MultiAsset != nil || p.Weighted != nil ||
		p.RaydiumCLMM != nil || p.OrcaWhirlpool != nil || p.RaydiumCPMM != nil || p.SingletonCL != nil || p.Stable != nil || p.V2 != nil || p.V3 != nil {
		return false
	}
	if len(v.TokenImplementations) != 0 && len(v.TokenImplementations) != 2 {
		return false
	}
	for i, mint := range [2]string{p.Token0, p.Token1} {
		var implementation *domain.TridentContractIdentity
		if len(v.TokenImplementations) == 2 {
			implementation = v.TokenImplementations[i]
		}
		proxy := chain == "evm:137" && mint == domain.TridentPolygonUSDCE
		if proxy && v.ExpectedTokenCodeSHA256[i] != domain.TridentPolygonUSDCEProxyCode {
			return false
		}
		if proxy != (implementation != nil) || implementation != nil && (implementation.Address == mint || implementation.Address == domain.SingletonZeroAddress ||
			domain.ValidateEVMIdentity(implementation.Address, implementation.CodeSHA256) != nil) {
			return false
		}
	}

	seen := make(map[string]bool)
	for _, identity := range []domain.TridentContractIdentity{v.Factory, v.MasterDeployer, v.BentoBox,
		{Address: p.ID, CodeSHA256: v.ExpectedPoolCodeSHA256}, {Address: p.Token0, CodeSHA256: v.ExpectedTokenCodeSHA256[0]},
		{Address: p.Token1, CodeSHA256: v.ExpectedTokenCodeSHA256[1]}} {
		if domain.ValidateEVMIdentity(identity.Address, identity.CodeSHA256) != nil || identity.Address == domain.SingletonZeroAddress || seen[identity.Address] {
			return false
		}
		seen[identity.Address] = true
	}
	return true
}
