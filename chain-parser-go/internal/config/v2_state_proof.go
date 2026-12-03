package config

import "xone/chain-parser-go/internal/domain"

const EthereumUniswapV2Factory = "0x5c69bee701ef814a2b6a3edd4b1652cb9cc5aa6f"
const BNBSmartChainPancakeV2Factory = "0xca143ce32fe78f1f7019d7d551a6402fc5350c73"
const PancakeV2FactoryCodeSHA256 = "74aa65f879c1865d63680e869d990a43a151431b52836929dd0d166e4f056f7f"
const PancakeV2PairCodeSHA256 = "ab89a0244c7e5a86aa8e1673b4c5b825db93bc406c7934e923ebb0a7c4548ac7"
const ArbitrumSushiV2FactorySHA256 = "ac64b67a48884da66006b81bf9f3c9507b8faf085eee24bbe5a79396b080e15c"

func (c Chain) validUniswapV2StateProof() bool {
	if c.Key != "evm:1" || c.Genesis != "0xd4e56740f876aef8c010b86a40d5f56745a118d0906a34e69aec8c0db1cb8fa3" || c.BlockIntegrity != "known-evm-native-commitments-v2" || c.NativeProof == nil {
		return false
	}
	for _, p := range c.Pools {
		if p.Protocol == "uniswap-v2" && !p.IsEthereumUniswapV2Pool() {
			return false
		}
	}
	if c.DynamicCatalog != nil {
		for _, source := range c.DynamicCatalog.Sources {
			if source.Version == "uniswap-v2" && (source.Address != EthereumUniswapV2Factory || source.PoolCodeSHA256 != domain.V2CompletePairCodeSHA256 || source.FactoryCodeSHA256 != domain.V2CompleteFactoryCodeSHA256) {
				return false
			}
		}
	}
	return true
}

func (p PoolConfig) IsEthereumUniswapV2Pool() bool {
	return p.Protocol == "uniswap-v2" && p.V2 != nil &&
		p.V2.ExpectedFactory == EthereumUniswapV2Factory && p.V2.ExpectedCodeSHA256 == domain.V2CompletePairCodeSHA256 &&
		p.Token0 < p.Token1 && p.FeeNumerator == 3 && p.FeeDenominator == 1000
}

func (c Chain) validPancakeV2StateProof() bool {
	if c.Key != "evm:56" || c.Genesis != bnbSmartChainGenesis || c.BlockIntegrity != "known-evm-native-commitments-v2" || c.NativeProof == nil {
		return false
	}
	for _, pool := range c.Pools {
		if pool.Protocol == "pancake-v2" && !pool.IsBNBSmartChainPancakeV2Pool() {
			return false
		}
	}
	if c.DynamicCatalog != nil {
		for _, source := range c.DynamicCatalog.Sources {
			if source.Version == "pancake-v2" && (source.Address != BNBSmartChainPancakeV2Factory || source.PoolCodeSHA256 != PancakeV2PairCodeSHA256 || source.FactoryCodeSHA256 != PancakeV2FactoryCodeSHA256) {
				return false
			}
		}
	}
	return true
}

func (p PoolConfig) IsBNBSmartChainPancakeV2Pool() bool {
	return p.Protocol == "pancake-v2" && p.V2 != nil &&
		p.V2.ExpectedFactory == BNBSmartChainPancakeV2Factory && p.V2.ExpectedCodeSHA256 == PancakeV2PairCodeSHA256 &&
		p.Token0 < p.Token1 && p.FeeNumerator == 25 && p.FeeDenominator == 10000
}

func (c Chain) HasArbitrumSushiV2ProofDeployment() bool {
	return c.Key == "evm:42161" && c.Genesis == "0x7ee576b35482195fc49205cec9af72ce14f003b9ae69f6ba0faef4514be8b442" &&
		c.BlockIntegrity == "known-evm-native-commitments-v2" && c.NativeProof != nil
}

func (c Chain) validSushiV2StateProof() bool {
	if !c.HasArbitrumSushiV2ProofDeployment() {
		return false
	}
	for _, pool := range c.Pools {
		if pool.Protocol == "sushiswap-v2" && !pool.IsArbitrumSushiV2Pool() {
			return false
		}
	}
	return true
}

func (p PoolConfig) IsArbitrumSushiV2Pool() bool {
	return p.Protocol == "sushiswap-v2" && p.V2 != nil &&
		p.V2.ExpectedFactory == domain.ArbitrumSushiV2Factory && p.V2.ExpectedCodeSHA256 == domain.ArbitrumSushiV2PairSHA256 &&
		p.Token0 < p.Token1 && p.FeeNumerator == 3 && p.FeeDenominator == 1000
}
