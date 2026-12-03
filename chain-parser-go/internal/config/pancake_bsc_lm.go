package config

import "xone/chain-parser-go/internal/domain"

type BscPredecessorConfig struct {
	Address    string `json:"address"`
	CodeSHA256 string `json:"code_sha256"`
}
type PancakeBscLmConfig struct {
	Ledger       PancakeLmConfig        `json:"ledger"`
	Predecessors []BscPredecessorConfig `json:"predecessors"`
}

// PancakeBscLmDiscoveryConfig pins the supported MasterChef deployment and the
// runtime of each token reviewed for standard transfer behavior.
type PancakeBscLmDiscoveryConfig struct {
	MasterChef           string            `json:"master_chef"`
	MasterChefCodeSHA256 string            `json:"master_chef_code_sha256"`
	Cake                 string            `json:"cake"`
	Weth                 string            `json:"weth"`
	PositionManager      string            `json:"position_manager"`
	TokenCodeSHA256      map[string]string `json:"token_code_sha256"`
	MaxObservations      uint32            `json:"max_observations"`
	TickReadMulticall    bool              `json:"tick_read_multicall,omitempty"`
}

func (c Chain) validPancakeBscLmStateProof() bool {
	if !c.validV3StateProof("pancake-v3", OfficialPancakeV3BSCPool076) {
		return false
	}
	profile := V3PoolTemplateConfig{Profile: OfficialPancakeV3BSCPool076}
	for _, p := range c.Pools {
		if p.Protocol != domain.PancakeBscLmProtocol {
			continue
		}
		if p.PancakeBscLm == nil {
			return false
		}
		ledger := p.PancakeBscLm.Ledger
		if _, err := profile.Deployment(c.Key, c.Genesis, ledger.ExpectedFactory, ledger.ExpectedFactoryCodeSHA256); err != nil {
			return false
		}
	}
	return true
}

func (s FactoryDeployment) validatePancakeBscLmDiscovery(chain string) bool {
	c := s.PancakeBscLm
	if chain != "evm:56" || s.Version != "pancake-v3" || s.PoolTemplate == nil || s.PoolTemplate.Profile != OfficialPancakeV3BSCPool076 ||
		s.TickWordRadius > 16 || s.MaxInitializedTicks > 4096 || s.MaxSteps > 8192 || c.MaxObservations == 0 || c.MaxObservations > 4096 ||
		len(c.TokenCodeSHA256) < 2 || len(c.TokenCodeSHA256) > 4096 || !catalogHex(c.MasterChefCodeSHA256, 32, false) {
		return false
	}
	for _, address := range []string{c.MasterChef, c.Cake, c.Weth, c.PositionManager} {
		if !catalogHex(address, 20, true) {
			return false
		}
	}
	for address, digest := range c.TokenCodeSHA256 {
		if !catalogHex(address, 20, true) || !catalogHex(digest, 32, false) {
			return false
		}
	}
	return true
}

func (p PoolConfig) validatePancakeBscLm(chain string) bool {
	if p.Protocol != domain.PancakeBscLmProtocol || p.PancakeBscLm == nil || len(p.PancakeBscLm.Predecessors) != 3 || p.PancakeLm != nil {
		return false
	}
	c := p.PancakeBscLm
	projected := p
	projected.PancakeBscLm = nil
	projected.Protocol = domain.PancakeLmProtocol
	projected.PancakeLm = &c.Ledger
	if !projected.validatePancakeLm(chain) {
		return false
	}
	distinct := map[string]bool{p.ID: true, p.Token0: true, p.Token1: true, c.Ledger.ExpectedFactory: true, c.Ledger.ExpectedLmPool: true, c.Ledger.ExpectedMasterChef: true}
	for _, x := range c.Predecessors {
		if domain.ValidateEVMIdentity(x.Address, x.CodeSHA256) != nil || x.Address == domain.SingletonZeroAddress || distinct[x.Address] {
			return false
		}
		distinct[x.Address] = true
	}
	return true
}
