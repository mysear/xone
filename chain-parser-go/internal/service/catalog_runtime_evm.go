package service

import (
	"context"
	"encoding/hex"
	"errors"
	"fmt"
	"strings"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/rpc"
)

func (r *CatalogRuntime) methodControls(ctx context.Context, c *rpc.Client, a ingest.CatalogAnchor) error {
	s := r.options.Config.Sources[0]
	if err := r.verifyFactoryCode(ctx, c, s.Address, a.Hash); err != nil {
		return err
	}
	data := CatalogBlockHashControlData(s.Version)
	params := map[string]string{"to": s.Address, "data": data}
	var value string
	if err := c.Call(ctx, "eth_call", []any{params, map[string]any{"blockHash": a.Hash, "requireCanonical": true}}, &value); err != nil {
		return err
	}
	if _, err := catalogWord(value); err != nil {
		return err
	}
	control, err := c.BlockHashControl(ctx, rpc.BlockHashControlRequest{
		Chain: a.Chain, Purpose: rpc.CatalogMethodsControl, AnchorHash: a.Hash, Target: s.Address + "/" + data,
	})
	if err != nil {
		return err
	}
	negative := map[string]any{"blockHash": control, "requireCanonical": true}
	for _, test := range []struct {
		method string
		target any
	}{{"eth_getCode", s.Address}, {"eth_call", params}} {
		var ignored string
		err := c.Call(ctx, test.method, []any{test.target, negative}, &ignored)
		if err == nil {
			return errors.New("CATALOG_BLOCK_SELECTOR_IGNORED")
		}
		if !rpc.IsMissingBlockControl(err) {
			return err
		}
	}
	return nil
}

// CatalogBlockHashControlData returns the original factory getter used in both
// arms of its block selector qualification.
func CatalogBlockHashControlData(version string) string {
	switch version {
	case ingest.UniswapV3Factory:
		return "0x22afcccb" + fmt.Sprintf("%064x", 3000)
	case ingest.PancakeV3Factory:
		return "0x22afcccb" + fmt.Sprintf("%064x", 2500)
	case ingest.AerodromeV2Factory, ingest.VelodromeV2Factory, ingest.SlipstreamFactory:
		return "0xefde4e64" // allPoolsLength()
	case ingest.LfjV21Factory:
		return "0x4e937c3a" // getNumberOfLBPairs()
	default:
		return "0x574f2ba3" // allPairsLength()
	}
}
func catalogWord(value string) ([]byte, error) {
	if !strings.HasPrefix(value, "0x") || len(value) != 66 {
		return nil, ingest.ErrFactoryAdmission
	}
	raw, err := hex.DecodeString(value[2:])
	if err != nil {
		return nil, ingest.ErrFactoryAdmission
	}
	return raw, nil
}
func catalogAddressWord(value string) (string, error) {
	raw, err := catalogWord(value)
	if err != nil {
		return "", err
	}
	if strings.Trim(hex.EncodeToString(raw[:12]), "0") != "" {
		return "", ingest.ErrFactoryAdmission
	}
	return "0x" + hex.EncodeToString(raw[12:]), nil
}
func (r *CatalogRuntime) readCurrent(ctx context.Context, client *rpc.Client, c ingest.FactoryCandidate, a ingest.CatalogAnchor) (RuntimeCatalogEntry, error) {
	fail := func(err error) (RuntimeCatalogEntry, error) { return RuntimeCatalogEntry{}, err }
	s, err := r.deployment(c.Factory)
	if err != nil {
		return fail(err)
	}
	if s.Version != c.Version || s.ProvenanceID != c.ProvenanceID {
		return fail(ingest.ErrFactorySource)
	}
	if err = r.verifyFactoryCode(ctx, client, c.Factory, a.Hash); err != nil {
		return fail(err)
	}
	poolConfig := config.PoolConfig{ID: c.Pool, Protocol: c.Version, Token0: c.Token0, Token1: c.Token1}
	var templateBinding *V3TemplateBinding
	data := "0xe6a43905" + strings.Repeat("0", 24) + c.Token0[2:] + strings.Repeat("0", 24) + c.Token1[2:]
	switch c.Version {
	case ingest.UniswapV2Factory, ingest.PancakeV2Factory, ingest.SushiV2Factory:
		poolConfig.FeeNumerator, poolConfig.FeeDenominator = 3, 1000
		if c.Version == ingest.PancakeV2Factory {
			profile, ok := domain.Protocol(c.Version)
			if !ok || profile.Family != "v2" || profile.FeeDenominator == 0 {
				return fail(ingest.ErrFactorySource)
			}
			poolConfig.FeeNumerator, poolConfig.FeeDenominator = profile.FeeNumerator, profile.FeeDenominator
		}
		poolConfig.V2 = &config.V2PoolConfig{ExpectedFactory: c.Factory, ExpectedCodeSHA256: s.PoolCodeSHA256}
	case ingest.AerodromeV2Factory, ingest.VelodromeV2Factory:
		stable := 0
		poolConfig.Protocol = c.Version + "-volatile"
		if c.Stable {
			stable = 1
			poolConfig.Protocol = c.Version + "-stable"
		}
		data = "0x79bc57d5" + strings.Repeat("0", 24) + c.Token0[2:] + strings.Repeat("0", 24) + c.Token1[2:] + fmt.Sprintf("%064x", stable)
		poolConfig.Stable = &config.StablePoolConfig{
			ExpectedCodeSHA256:               s.PoolCodeSHA256,
			ExpectedImplementation:           s.PoolImplementation,
			ExpectedImplementationCodeSHA256: s.PoolImplementationCodeSHA256,
			ExpectedFactory:                  s.Address,
			ExpectedFactoryCodeSHA256:        s.FactoryCodeSHA256,
		}
	case ingest.UniswapV3Factory, ingest.PancakeV3Factory:
		data = "0x1698ee82" + strings.Repeat("0", 24) + c.Token0[2:] + strings.Repeat("0", 24) + c.Token1[2:] + fmt.Sprintf("%064x", c.Fee)
		poolConfig.FeeNumerator = uint64(c.Fee)
		poolConfig.FeeDenominator = 1000000
		poolSHA := s.PoolCodeSHA256
		if s.PoolTemplate != nil {
			poolSHA, err = r.readOfficialV3Runtime(ctx, client, s, c, a)
			if err != nil {
				return fail(err)
			}
			deployment, err := s.PoolTemplate.Deployment(r.options.Chain.Key, r.options.Chain.Genesis, c.Factory, s.FactoryCodeSHA256)
			if err != nil {
				return fail(err)
			}
			templateBinding = officialV3Binding(*s.PoolTemplate, deployment, poolSHA)
		}
		poolConfig.V3 = &config.V3PoolConfig{ExpectedFactory: c.Factory, ExpectedFactoryCodeSHA256: s.FactoryCodeSHA256, ExpectedCodeSHA256: poolSHA, TickWordRadius: s.TickWordRadius, MaxInitializedTicks: s.MaxInitializedTicks, MaxSteps: s.MaxSteps}
	case ingest.SlipstreamFactory:
		data = "0x28af8d0b" + strings.Repeat("0", 24) + c.Token0[2:] + strings.Repeat("0", 24) + c.Token1[2:] + fmt.Sprintf("%064x", c.TickSpacing)
		var valid bool
		poolConfig, valid = s.SlipstreamPool(c.Pool, c.Token0, c.Token1)
		if !valid {
			return fail(ingest.ErrFactoryAdmission)
		}
	case ingest.LfjV21Factory:
		var valid bool
		poolConfig, valid = s.LfjPool(c.Pool, c.Token0, c.Token1, c.BinStep)
		if !valid {
			return fail(ingest.ErrFactoryAdmission)
		}
		data = "0x704037bd" + strings.Repeat("0", 24) + c.Token0[2:] + strings.Repeat("0", 24) + c.Token1[2:] + fmt.Sprintf("%064x", c.BinStep)
	default:
		return fail(ingest.ErrFactorySource)
	}
	provenRegistry := r.options.Chain.OPStackV2StateProof &&
		(c.Version == ingest.AerodromeV2Factory || c.Version == ingest.VelodromeV2Factory) ||
		r.options.Chain.LFJV21StateProof && c.Version == ingest.LfjV21Factory ||
		r.options.Chain.SlipstreamStateProof && c.Version == ingest.SlipstreamFactory ||
		r.options.Chain.SushiV2StateProof && c.Version == ingest.SushiV2Factory ||
		r.options.Chain.PancakeBscLmStateProof && c.Version == ingest.PancakeV3Factory
	if !provenRegistry {
		var member string
		if err = client.Call(ctx, "eth_call", []any{map[string]string{"to": c.Factory, "data": data}, map[string]any{"blockHash": a.Hash, "requireCanonical": true}}, &member); err != nil {
			return fail(err)
		}
		if c.Version == ingest.LfjV21Factory {
			if len(member) != 258 || !strings.HasPrefix(member, "0x") ||
				member[2:66] != fmt.Sprintf("%064x", c.BinStep) ||
				(member[130:194] != fmt.Sprintf("%064x", 0) && member[130:194] != fmt.Sprintf("%064x", 1)) ||
				member[194:] != fmt.Sprintf("%064x", 0) {
				return fail(ingest.ErrFactoryAdmission)
			}
			member = "0x" + member[66:130]
		}
		address, err := catalogAddressWord(member)
		if err != nil || address != c.Pool {
			return fail(ingest.ErrFactoryAdmission)
		}
	}
	if s.PancakeBscLm != nil {
		if err = bindCatalogPancakeBscLm(ctx, client, s.PancakeBscLm, &poolConfig, a.Hash); err != nil {
			return fail(err)
		}
	}
	chain := r.options.Chain
	chain.Pools = []config.PoolConfig{poolConfig}
	adapter := evm.Adapter{Client: client, Chain: chain, OPOriginProofFile: r.options.OPOriginProofFile, OPOriginMaxAgeMS: r.options.OPOriginMaxAgeMS}
	block, pools, err := adapter.ReadCatalogCandidateState(ctx, fmt.Sprintf("0x%x", a.Height), c.TickSpacing)
	if err == evm.ErrV3PoolUninitialized {
		if block.Number != a.Height || !rpc.SameEVMHash(block.Hash, a.Hash) {
			return fail(ingest.ErrFactoryStale)
		}
		return fail(ingest.ErrFactoryCandidateDeferred)
	}
	if err != nil {
		return fail(err)
	}
	if block.Number != a.Height || !rpc.SameEVMHash(block.Hash, a.Hash) || len(pools) != 1 {
		return fail(ingest.ErrFactoryStale)
	}
	pool := pools[0]
	if pool.PoolID != c.Pool || pool.Token0 != c.Token0 || pool.Token1 != c.Token1 || pool.Protocol != poolConfig.Protocol {
		return fail(ingest.ErrFactoryAdmission)
	}
	if c.Version == ingest.UniswapV3Factory || c.Version == ingest.PancakeV3Factory {
		core := pool.V3
		if pool.PancakeBscLm != nil {
			core = pool.PancakeBscLm.Ledger.Core
		}
		if core == nil || core.Factory != c.Factory ||
			pool.FeeNumerator != uint64(c.Fee) || core.TickSpacing != c.TickSpacing {
			return fail(ingest.ErrFactoryAdmission)
		}
	}
	if c.Version == ingest.SlipstreamFactory &&
		(pool.SlipstreamContext == nil || pool.SlipstreamContext.Core == nil || pool.SlipstreamContext.Core.TickSpacing != c.TickSpacing) {
		return fail(ingest.ErrFactoryAdmission)
	}
	if c.Version == ingest.LfjV21Factory &&
		(pool.Lfj == nil || pool.Lfj.Factory != c.Factory || pool.Lfj.BinStep != c.BinStep) {
		return fail(ingest.ErrFactoryAdmission)
	}
	if err = pool.Validate(); err != nil {
		return fail(err)
	}
	if poolConfig.Stable != nil {
		poolConfig.FeeNumerator, poolConfig.FeeDenominator = pool.FeeNumerator, pool.FeeDenominator
	}
	// Existing adapter validation is the authority for reserve/tick/fee state.
	// The digest commits all of that actual state rather than a config or event.
	digest, err := catalogPoolStateDigest(a, pool)
	if err != nil {
		return fail(err)
	}
	return RuntimeCatalogEntry{Admission: ingest.PoolAdmission{Candidate: c, At: a, StateDigest: digest}, Config: poolConfig, Pool: pool, TemplateBinding: templateBinding}, nil
}

func catalogPoolStateDigest(anchor ingest.CatalogAnchor, pool domain.Pool) (string, error) {
	digest, err := domain.Hash(struct {
		Anchor ingest.CatalogAnchor
		Pool   domain.Pool
	}{anchor, pool})
	if err != nil {
		return "", err
	}
	return "0x" + digest, nil
}

// CatalogConfigs returns only admitted entries at the exact owner fence. The
// caller still joins them to one complete reducer snapshot before scope ready.
func CatalogConfigs(s RuntimeCatalogSnapshot, f CatalogFence, ids []string) ([]config.PoolConfig, error) {
	if !s.Ready || s.Namespace != ingest.CatalogOnline || s.Fence != f || s.Anchor.Generation != f.Generation || len(ids) == 0 || len(ids) > 1024 {
		return nil, ingest.ErrFactoryStale
	}
	byID := map[string]config.PoolConfig{}
	for _, entry := range s.Entries {
		byID[entry.Config.ID] = entry.Config
	}
	seen := map[string]bool{}
	configs := make([]config.PoolConfig, 0, len(ids))
	for _, id := range ids {
		p, ok := byID[id]
		if !ok || seen[id] {
			return nil, ingest.ErrFactoryAdmission
		}
		seen[id] = true
		configs = append(configs, cloneDynamicPoolConfig(p))
	}
	return configs, nil
}
