package domain

import (
	"encoding/hex"
	"errors"
	"math/big"
	"strings"

	pb "xone/common/protoc/golang/dexpb"
)

const TridentProtocol = "sushiswap-trident-constant-product"
const TridentAdapter = "sushiswap-trident/b4f1e3bd-constant-product-1"
const TridentFeeDenominator = 10_000
const TridentPolygonUSDCE = "0x2791bca1f2de4661ed88a30c99a7a9449aa84174"
const TridentPolygonUSDCEProxyCode = "edca5f058a3c0bc46ad3dd4073a7ff525338aad88cf2c502aa049432addad0ba"
const TridentPolygonUSDCEImplementationSlot = "0xbaab7dbf64751104133af04abc7d9979f0fda3b059a322a8333f533d3f32bf7f"

type TridentContractIdentity struct {
	Address    string `json:"address"`
	CodeSHA256 string `json:"code_sha256"`
}

type TridentBentoTokenState struct {
	Implementation      *TridentContractIdentity `json:"implementation,omitempty"`
	TokenCodeSHA256     string                   `json:"token_code_sha256"`
	ReserveShares       Amount                   `json:"reserve_shares"`
	BalanceShares       Amount                   `json:"balance_shares"`
	Elastic             Amount                   `json:"elastic"`
	Base                Amount                   `json:"base"`
	LiquidBalance       Amount                   `json:"liquid_balance"`
	PriceCumulativeLast Amount                   `json:"price_cumulative_last"`
}

type TridentState struct {
	PoolCodeSHA256     string                    `json:"pool_code_sha256"`
	Factory            TridentContractIdentity   `json:"factory"`
	MasterDeployer     TridentContractIdentity   `json:"master_deployer"`
	BentoBox           TridentContractIdentity   `json:"bento_box"`
	Tokens             [2]TridentBentoTokenState `json:"tokens"`
	Fee                uint32                    `json:"fee"`
	TWAP               bool                      `json:"twap"`
	BlockTimestampLast uint32                    `json:"block_timestamp_last"`
	BlockHash          string                    `json:"block_hash"`
	TimestampMS        uint64                    `json:"timestamp_ms"`
}

func validateTridentDependencies(pools []Pool) error {
	type vaultKey struct{ chain, address string }
	type vaultIdentity struct {
		code, block string
		timestamp   uint64
	}
	type tokenKey struct {
		vault vaultKey
		mint  string
	}
	type tokenObservation struct {
		base, elastic, liquid Amount
	}
	type tokenIdentity struct {
		implementation TridentContractIdentity
		code           string
	}
	vaults := map[vaultKey]vaultIdentity{}
	contractCodes := map[[3]string]string{}
	tokenIdentities := map[[3]string]tokenIdentity{}
	tokens := map[tokenKey]tokenObservation{}
	remaining := map[tokenKey]*big.Int{}
	for _, pool := range pools {
		state := pool.TridentConstantProduct
		if state == nil {
			continue
		}
		checkCode := func(address, digest string) bool {
			key := [3]string{pool.ChainKey, state.BlockHash, address}
			if old, ok := contractCodes[key]; ok && old != digest {
				return false
			}
			contractCodes[key] = digest
			return true
		}
		vault := vaultKey{pool.ChainKey, state.BentoBox.Address}
		identity := vaultIdentity{state.BentoBox.CodeSHA256, state.BlockHash, state.TimestampMS}
		if old, ok := vaults[vault]; ok && old != identity {
			return errors.New("TRIDENT_BENTO_DEPENDENCY")
		}
		vaults[vault] = identity
		for _, contract := range [...]TridentContractIdentity{
			state.Factory, state.MasterDeployer, state.BentoBox, {pool.PoolID, state.PoolCodeSHA256},
		} {
			if !checkCode(contract.Address, contract.CodeSHA256) {
				return errors.New("TRIDENT_CODE_DEPENDENCY")
			}
		}
		for i, mint := range [2]string{pool.Token0, pool.Token1} {
			token := state.Tokens[i]
			key := tokenKey{vault, mint}
			identity := tokenIdentity{code: token.TokenCodeSHA256}
			if token.Implementation != nil {
				identity.implementation = *token.Implementation
			}
			identityKey := [3]string{pool.ChainKey, state.BlockHash, mint}
			if old, ok := tokenIdentities[identityKey]; ok && old != identity {
				return errors.New("TRIDENT_BENTO_TOKEN_DEPENDENCY")
			}
			tokenIdentities[identityKey] = identity
			if !checkCode(mint, token.TokenCodeSHA256) || token.Implementation != nil &&
				!checkCode(token.Implementation.Address, token.Implementation.CodeSHA256) {
				return errors.New("TRIDENT_CODE_DEPENDENCY")
			}
			observation := tokenObservation{base: token.Base, elastic: token.Elastic, liquid: token.LiquidBalance}
			if old, ok := tokens[key]; ok && old != observation {
				return errors.New("TRIDENT_BENTO_TOKEN_DEPENDENCY")
			}
			tokens[key] = observation
			available := remaining[key]
			if available == nil {
				available = token.Base.Big()
			}
			balance := token.BalanceShares.Big()
			if available == nil || balance == nil || balance.Sign() < 0 || available.Cmp(balance) < 0 {
				return errors.New("TRIDENT_BENTO_SHARE_ACCOUNTING")
			}
			remaining[key] = available.Sub(available, balance)
		}
	}
	return nil
}

func (s *TridentState) validate(p Pool) error {
	if s == nil || !strings.HasPrefix(p.ChainKey, "evm:") || ValidateChain(p.ChainKey) != nil ||
		p.AdapterVersion != TridentAdapter || p.TokenBehavior != "standard" || p.Token0 >= p.Token1 ||
		p.Reserve0 != "0" || p.Reserve1 != "0" || p.FeeDenominator != TridentFeeDenominator || p.FeeNumerator != uint64(s.Fee) {
		return errors.New("TRIDENT_PROFILE")
	}
	seen := make(map[string]bool)
	for _, identity := range []TridentContractIdentity{s.Factory, s.MasterDeployer, s.BentoBox,
		{p.PoolID, s.PoolCodeSHA256}, {p.Token0, s.Tokens[0].TokenCodeSHA256}, {p.Token1, s.Tokens[1].TokenCodeSHA256}} {
		if ValidateEVMIdentity(identity.Address, identity.CodeSHA256) != nil || identity.Address == SingletonZeroAddress || seen[identity.Address] {
			return errors.New("TRIDENT_CONTRACT_IDENTITY")
		}
		seen[identity.Address] = true
	}
	for i, address := range [2]string{p.Token0, p.Token1} {
		token := s.Tokens[i]
		if token.Implementation != nil &&
			(p.ChainKey != "evm:137" || address != TridentPolygonUSDCE ||
				token.TokenCodeSHA256 != TridentPolygonUSDCEProxyCode || seen[token.Implementation.Address]) {
			return errors.New("TRIDENT_TOKEN_PROXY_BINDING")
		}
	}
	return s.validateState()
}

func (s *TridentState) validateState() error {
	hash := strings.TrimPrefix(s.BlockHash, "0x")
	if len(s.BlockHash) != 66 || ValidateEVMIdentity(SingletonZeroAddress, hash) != nil || s.TimestampMS%1000 != 0 ||
		s.Fee > TridentFeeDenominator || !s.TWAP && s.BlockTimestampLast != 0 {
		return errors.New("TRIDENT_STATE")
	}
	for _, digest := range []string{s.PoolCodeSHA256, s.Factory.CodeSHA256, s.MasterDeployer.CodeSHA256, s.BentoBox.CodeSHA256,
		s.Tokens[0].TokenCodeSHA256, s.Tokens[1].TokenCodeSHA256} {
		if ValidateEVMIdentity(SingletonZeroAddress, digest) != nil {
			return errors.New("TRIDENT_CODE_IDENTITY")
		}
	}
	for _, token := range s.Tokens {
		if impl := token.Implementation; impl != nil &&
			(impl.Address == SingletonZeroAddress || ValidateEVMIdentity(impl.Address, impl.CodeSHA256) != nil) {
			return errors.New("TRIDENT_TOKEN_PROXY_BINDING")
		}
		for _, value := range []struct {
			amount Amount
			width  int
		}{
			{token.ReserveShares, 112}, {token.BalanceShares, 128}, {token.Elastic, 128},
			{token.Base, 128}, {token.LiquidBalance, 128}, {token.PriceCumulativeLast, 256},
		} {
			if _, err := value.amount.Bytes(); err != nil || value.amount.Big().BitLen() > value.width {
				return errors.New("TRIDENT_AMOUNT_WIDTH")
			}
		}
		if token.ReserveShares == "0" || token.Elastic == "0" || token.ReserveShares.Big().Cmp(token.BalanceShares.Big()) > 0 ||
			token.BalanceShares.Big().Cmp(token.Base.Big()) > 0 || !s.TWAP && token.PriceCumulativeLast != "0" {
			return errors.New("TRIDENT_SHARE_STATE")
		}
	}
	return nil
}

func tridentToProto(s *TridentState) (*pb.TridentConstantProductState, error) {
	if s == nil {
		return nil, nil
	}
	if err := s.validateState(); err != nil {
		return nil, err
	}
	raw := func(value string) []byte { b, _ := hex.DecodeString(value); return b }
	amount := func(value Amount) *pb.Amount { b, _ := value.Bytes(); return &pb.Amount{Uint256Be: b} }
	identity := func(value TridentContractIdentity) *pb.TridentContractIdentity {
		return &pb.TridentContractIdentity{Address: value.Address, CodeSha256: raw(value.CodeSHA256)}
	}
	out := &pb.TridentConstantProductState{PoolCodeSha256: raw(s.PoolCodeSHA256), Factory: identity(s.Factory),
		MasterDeployer: identity(s.MasterDeployer), BentoBox: identity(s.BentoBox), Fee: &s.Fee, Twap: &s.TWAP,
		BlockTimestampLast: &s.BlockTimestampLast, BlockHash: raw(s.BlockHash[2:]), TimestampMs: &s.TimestampMS}
	for _, token := range s.Tokens {
		row := &pb.TridentBentoTokenState{TokenCodeSha256: raw(token.TokenCodeSHA256),
			ReserveShares: amount(token.ReserveShares), BalanceShares: amount(token.BalanceShares), Elastic: amount(token.Elastic),
			Base: amount(token.Base), LiquidBalance: amount(token.LiquidBalance), PriceCumulativeLast: amount(token.PriceCumulativeLast)}
		if token.Implementation != nil {
			row.Implementation = identity(*token.Implementation)
		}
		out.Tokens = append(out.Tokens, row)
	}
	return out, nil
}

func tridentFromProto(s *pb.TridentConstantProductState) (*TridentState, error) {
	if s == nil {
		return nil, nil
	}
	if s.Fee == nil || s.Twap == nil || s.BlockTimestampLast == nil || s.TimestampMs == nil || len(s.Tokens) != 2 ||
		s.Factory == nil || s.MasterDeployer == nil || s.BentoBox == nil {
		return nil, errors.New("TRIDENT_WIRE_FIELDS")
	}
	identity := func(value *pb.TridentContractIdentity) TridentContractIdentity {
		return TridentContractIdentity{Address: value.Address, CodeSHA256: hex.EncodeToString(value.CodeSha256)}
	}
	out := &TridentState{PoolCodeSHA256: hex.EncodeToString(s.PoolCodeSha256), Factory: identity(s.Factory),
		MasterDeployer: identity(s.MasterDeployer), BentoBox: identity(s.BentoBox), Fee: *s.Fee, TWAP: *s.Twap,
		BlockTimestampLast: *s.BlockTimestampLast, BlockHash: "0x" + hex.EncodeToString(s.BlockHash), TimestampMS: *s.TimestampMs}
	for i, token := range s.Tokens {
		if token == nil {
			return nil, errors.New("TRIDENT_WIRE_TOKEN")
		}
		target := &out.Tokens[i]
		target.TokenCodeSHA256 = hex.EncodeToString(token.TokenCodeSha256)
		if token.Implementation != nil {
			implementation := identity(token.Implementation)
			target.Implementation = &implementation
		}
		for _, field := range []struct {
			source *pb.Amount
			target *Amount
		}{
			{token.ReserveShares, &target.ReserveShares}, {token.BalanceShares, &target.BalanceShares}, {token.Elastic, &target.Elastic},
			{token.Base, &target.Base}, {token.LiquidBalance, &target.LiquidBalance}, {token.PriceCumulativeLast, &target.PriceCumulativeLast},
		} {
			if field.source == nil {
				return nil, errors.New("TRIDENT_WIRE_AMOUNT")
			}
			value, err := AmountFromBytes(field.source.Uint256Be)
			if err != nil {
				return nil, err
			}
			*field.target = value
		}
	}
	return out, out.validateState()
}
