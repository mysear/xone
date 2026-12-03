package config

import "xone/chain-parser-go/internal/domain"

type OPStackV2Deployment struct {
	Genesis, Version, Factory, Implementation        string
	FactorySHA256, ImplementationSHA256, CloneSHA256 string
	FactoryCodeHash, ImplementationCodeHash          string
	DeploymentHeight                                 uint64
	RegistrySlot, IsPoolSlot, CustomFeeSlot          uint64
}

// These deployments are pinned to the original Solidity 0.8.19 Factory and
// Pool runtimes. Both chains use the same pool layout and different factories.
var opStackV2Deployments = map[string]OPStackV2Deployment{
	"evm:8453": {
		Genesis: "0xf712aa9241cc24369b143cf6dce85f0902a9731e70d66818a3a5845b296c73dd",
		Version: "aerodrome-v2", Factory: "0x420dd381b31aef6683db6b902084cb0ffece40da",
		Implementation:         "0xa4e46b4f701c62e14df11b48dce76a7d793cd6d7",
		FactorySHA256:          "103dcf0119df9222aef2686cc14b8377beb9593cd36d0c1f21bc823293044935",
		ImplementationSHA256:   "20f608a4646c1646912f6051cf6622a6f4cad87bad987324d755f105799788df",
		CloneSHA256:            "286e41d55e4b2dfea60a0917e82134b7c2922c11a17bd93fa43943c26ef0f7a5",
		FactoryCodeHash:        "0xe2a176e5d2bcfb214b784ec6d6733708a6376a464f203cc265c284c9f349fea3",
		ImplementationCodeHash: "0xd22754a0a3b39db7298dbbc2be1e34b34320988ea67065c85fa28ae66c02d31e",
		DeploymentHeight:       3200559, RegistrySlot: 5, IsPoolSlot: 7, CustomFeeSlot: 8,
	},
	"evm:10": {
		Genesis: "0x7ca38a1916c42007829c55e69d3e9a73265554b586a499015373241b8a3fa48b",
		Version: "velodrome-v2", Factory: "0xf1046053aa5682b4f9a81b5481394da16be5ff5a",
		Implementation:         "0x95885af5492195f0754be71ad1545fe81364e531",
		FactorySHA256:          "c8271e0cebe020b6892186a40b8a948058aff8232f2f077a3e6528efaec2d292",
		ImplementationSHA256:   "da15bb43edf6258b3b5e6a1a2ff807736b79e213901e9b76bb4851d5fa6835b3",
		CloneSHA256:            "0d8ec699b570e458378e593547d814ae86037f5f895b09963c778325b8b607cc",
		FactoryCodeHash:        "0x550399c9f73f73cc4bd8294c72155db44f7832fbc84fa190f38168869f90a8d4",
		ImplementationCodeHash: "0x6a4a3ed659632c1f4920ffb47208c9bd8a6ff8acda6d51ca878642acb52c7d02",
		DeploymentHeight:       105896804, RegistrySlot: 8, IsPoolSlot: 10, CustomFeeSlot: 11,
	},
}

func (c Chain) OPStackV2ProofDeployment() (OPStackV2Deployment, bool) {
	d, ok := opStackV2Deployments[c.Key]
	return d, ok && d.Genesis == c.Genesis && c.BlockIntegrity == "known-evm-native-commitments-v2" && c.NativeProof != nil
}

func (d OPStackV2Deployment) MatchesPool(pool PoolConfig) bool {
	v := pool.Stable
	return v != nil && (pool.Protocol == d.Version+"-stable" || pool.Protocol == d.Version+"-volatile") &&
		pool.Token0 < pool.Token1 && v.ExpectedFactory == d.Factory && v.ExpectedFactoryCodeSHA256 == d.FactorySHA256 &&
		v.ExpectedImplementation == d.Implementation && v.ExpectedImplementationCodeSHA256 == d.ImplementationSHA256 &&
		v.ExpectedCodeSHA256 == d.CloneSHA256
}

func (c Chain) validOPStackV2StateProof() bool {
	d, ok := c.OPStackV2ProofDeployment()
	if !ok {
		return false
	}
	for _, pool := range c.Pools {
		profile, ok := domain.Protocol(pool.Protocol)
		if ok && profile.Family == "aero" && !d.MatchesPool(pool) {
			return false
		}
	}
	if c.DynamicCatalog != nil {
		for _, s := range c.DynamicCatalog.Sources {
			if s.Version != "aerodrome-v2" && s.Version != "velodrome-v2" {
				continue
			}
			if s.Version != d.Version || s.Address != d.Factory || s.FactoryCodeSHA256 != d.FactorySHA256 ||
				s.PoolImplementation != d.Implementation || s.PoolImplementationCodeSHA256 != d.ImplementationSHA256 ||
				s.PoolCodeSHA256 != d.CloneSHA256 {
				return false
			}
		}
	}
	return true
}
