package config

import "xone/chain-parser-go/internal/domain"

const slipstreamFactoryVersion = "aerodrome-slipstream"

type SlipstreamDiscoveryConfig struct {
	Voter             string                 `json:"voter"`
	Origins           []string               `json:"origins"`
	SwapFeeModule     SlipstreamModuleConfig `json:"swap_fee_module"`
	UnstakedFeeModule SlipstreamModuleConfig `json:"unstaked_fee_module"`
	MaxObservations   uint32                 `json:"max_observations"`
	TokenCodeSHA256   map[string]string      `json:"token_code_sha256"`
}

func (s FactoryDeployment) validSlipstreamDiscovery(chain string) bool {
	d := s.Slipstream
	if chain != "evm:8453" || s.Version != slipstreamFactoryVersion || d == nil ||
		s.PoolTemplate != nil || len(d.TokenCodeSHA256) < 2 || len(d.TokenCodeSHA256) > 4096 ||
		!catalogHex(d.Voter, 20, true) || s.TickWordRadius > 16 ||
		s.MaxInitializedTicks == 0 || s.MaxInitializedTicks > 4096 || s.MaxSteps == 0 || s.MaxSteps > 8192 ||
		d.MaxObservations == 0 || d.MaxObservations > 4096 || len(d.Origins) > 16 ||
		d.SwapFeeModule.Validate(true) != nil || d.UnstakedFeeModule.Validate(false) != nil ||
		(d.SwapFeeModule.Kind == "dynamic" && len(d.Origins) == 0) {
		return false
	}
	seen := make(map[string]bool)
	for _, origin := range d.Origins {
		if !catalogHex(origin, 20, true) || seen[origin] {
			return false
		}
		seen[origin] = true
	}
	for token, digest := range d.TokenCodeSHA256 {
		if !catalogHex(token, 20, true) || !catalogHex(digest, 32, false) ||
			token == s.Address || token == s.PoolImplementation {
			return false
		}
	}
	return true
}

func (s FactoryDeployment) AllowsTokens(token0, token1 string) bool {
	return s.Slipstream == nil ||
		(s.Slipstream.TokenCodeSHA256[token0] != "" && s.Slipstream.TokenCodeSHA256[token1] != "")
}

func (s FactoryDeployment) SlipstreamPool(id, token0, token1 string) (PoolConfig, bool) {
	d := s.Slipstream
	if d == nil || !s.AllowsTokens(token0, token1) {
		return PoolConfig{}, false
	}
	pool := PoolConfig{ID: id, Protocol: domain.SlipstreamContextProtocol, Token0: token0, Token1: token1,
		FeeDenominator: 1000000, SlipstreamContext: &SlipstreamContextConfig{
			ExpectedCodeSHA256: s.PoolCodeSHA256, ExpectedImplementation: s.PoolImplementation,
			ExpectedImplementationCodeSHA256: s.PoolImplementationCodeSHA256,
			ExpectedFactory:                  s.Address, ExpectedFactoryCodeSHA256: s.FactoryCodeSHA256,
			ExpectedVoter: d.Voter, ExpectedVoterCodeSHA256: domain.SlipstreamVoterSHA256,
			ExpectedToken0CodeSHA256: d.TokenCodeSHA256[token0], ExpectedToken1CodeSHA256: d.TokenCodeSHA256[token1],
			TokenPolicy: "standard", Origins: d.Origins, SwapFeeModule: d.SwapFeeModule,
			UnstakedFeeModule: d.UnstakedFeeModule, TickWordRadius: s.TickWordRadius,
			MaxInitializedTicks: s.MaxInitializedTicks, MaxSteps: s.MaxSteps, MaxObservations: d.MaxObservations,
		}}
	return pool, pool.validateSlipstreamContext("evm:8453")
}
