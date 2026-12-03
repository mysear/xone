package config

import "xone/chain-parser-go/internal/domain"

// Original Base deployment, with the storage layouts of these exact runtimes.
const (
	SlipstreamProofFactory           = "0x5e7bb104d84c7cb9b682aac2f3d509f5f406809a"
	SlipstreamProofFactorySHA256     = "29a4d3127bb351bd76ca8a358395d1fab8e78e412e2a6bd126b929fe848354b6"
	SlipstreamProofImplementation    = "0xec8e5342b19977b4ef8892e02d8daecfa1315831"
	SlipstreamProofImplementationSHA = "32b6a58cda63ff463603ed87921decc25b2be3345e39314005a5c818df3e984a"
	SlipstreamProofCloneSHA          = "7fa75bb1ddfc1d399be748d957471bb8246b0bc09e19dd057b666eecb1dd93c2"
	SlipstreamProofVoter             = "0x16613524e02ad97edfef371bc883f2f5d6c480a5"
	SlipstreamProofDeploymentHeight  = 13843704
)

func (c Chain) HasSlipstreamProofDeployment() bool {
	return c.Key == "evm:8453" && c.Genesis == "0xf712aa9241cc24369b143cf6dce85f0902a9731e70d66818a3a5845b296c73dd" &&
		c.BlockIntegrity == "known-evm-native-commitments-v2" && c.NativeProof != nil
}

func matchesSlipstreamProof(factory, factorySHA, implementation, implementationSHA, cloneSHA string) bool {
	return factory == SlipstreamProofFactory && factorySHA == SlipstreamProofFactorySHA256 &&
		implementation == SlipstreamProofImplementation && implementationSHA == SlipstreamProofImplementationSHA && cloneSHA == SlipstreamProofCloneSHA
}

func (c Chain) validSlipstreamStateProof() bool {
	if !c.HasSlipstreamProofDeployment() {
		return false
	}
	for _, p := range c.Pools {
		switch p.Protocol {
		case slipstreamFactoryVersion:
			v := p.V3
			if v == nil || !matchesSlipstreamProof(v.ExpectedFactory, v.ExpectedFactoryCodeSHA256, v.ExpectedImplementation, v.ExpectedImplementationCodeSHA256, v.ExpectedCodeSHA256) {
				return false
			}
		case domain.SlipstreamContextProtocol:
			v := p.SlipstreamContext
			if v == nil || v.ExpectedVoter != SlipstreamProofVoter || !matchesSlipstreamProof(v.ExpectedFactory, v.ExpectedFactoryCodeSHA256, v.ExpectedImplementation, v.ExpectedImplementationCodeSHA256, v.ExpectedCodeSHA256) {
				return false
			}
		}
	}
	if c.DynamicCatalog != nil {
		for _, s := range c.DynamicCatalog.Sources {
			if s.Version == slipstreamFactoryVersion && (s.Slipstream == nil || s.Slipstream.Voter != SlipstreamProofVoter ||
				!matchesSlipstreamProof(s.Address, s.FactoryCodeSHA256, s.PoolImplementation, s.PoolImplementationCodeSHA256, s.PoolCodeSHA256)) {
				return false
			}
		}
	}
	return true
}
