package service

import (
	"context"
	"encoding/hex"
	"errors"

	"github.com/ethereum/go-ethereum/crypto"
	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/rpc"
)

// Resolve mutable LM pointers at the admission anchor. The existing state reader
// checks each resolved contract against its built-in runtime template and lineage.
func bindCatalogPancakeBscLm(ctx context.Context, client *rpc.Client, policy *config.PancakeBscLmDiscoveryConfig, pool *config.PoolConfig, hash string) error {
	anchor := map[string]any{"blockHash": hash, "requireCanonical": true}
	readAddress := func(to, signature string) (string, error) {
		selector := crypto.Keccak256([]byte(signature))[:4]
		var result string
		if err := client.Call(ctx, "eth_call", []any{map[string]string{"to": to, "data": "0x" + hex.EncodeToString(selector)}, anchor}, &result); err != nil {
			return "", err
		}
		return catalogAddressWord(result)
	}
	readDigest := func(address string) (string, error) {
		if address == domain.SingletonZeroAddress {
			return "", ingest.ErrFactoryAdmission
		}
		var code string
		if err := client.Call(ctx, "eth_getCode", []any{address, anchor}, &code); err != nil {
			return "", err
		}
		return catalogCodeDigest(code)
	}
	token0, token1 := policy.TokenCodeSHA256[pool.Token0], policy.TokenCodeSHA256[pool.Token1]
	if token0 == "" || token1 == "" {
		return ingest.ErrFactoryAdmission
	}
	lm, err := readAddress(pool.ID, "lmPool()")
	if err != nil {
		return err
	}
	if lm == domain.SingletonZeroAddress {
		for _, token := range []struct{ address, expected string }{
			{pool.Token0, token0}, {pool.Token1, token1},
		} {
			digest, err := readDigest(token.address)
			if err != nil {
				return err
			}
			if digest != token.expected {
				return ingest.ErrFactoryAdmission
			}
		}
		pool.V3.TickReadMulticall = policy.TickReadMulticall
		return nil
	}
	lmDigest, err := readDigest(lm)
	if err != nil {
		return err
	}
	predecessors := make([]config.BscPredecessorConfig, 0, 3)
	for _, signature := range []string{"firstLMPool()", "secondLMPool()", "thirdLMPool()"} {
		address, err := readAddress(lm, signature)
		if err != nil {
			return err
		}
		digest, err := readDigest(address)
		if err != nil {
			return err
		}
		predecessors = append(predecessors, config.BscPredecessorConfig{Address: address, CodeSHA256: digest})
	}
	core := pool.V3
	pool.PancakeBscLm = &config.PancakeBscLmConfig{
		Ledger: config.PancakeLmConfig{
			ExpectedFactory: core.ExpectedFactory, ExpectedFactoryCodeSHA256: core.ExpectedFactoryCodeSHA256,
			ExpectedCodeSHA256: core.ExpectedCodeSHA256, ExpectedLmPool: lm, ExpectedLmPoolCodeSHA256: lmDigest,
			ExpectedMasterChef: policy.MasterChef, ExpectedMasterChefCodeSHA256: policy.MasterChefCodeSHA256,
			ExpectedCake: policy.Cake, ExpectedWeth: policy.Weth, ExpectedPositionManager: policy.PositionManager,
			ExpectedToken0CodeSHA256: token0, ExpectedToken1CodeSHA256: token1, TokenPolicy: "standard",
			TickWordRadius: core.TickWordRadius, MaxInitializedTicks: core.MaxInitializedTicks, MaxSteps: core.MaxSteps,
			MaxObservations: policy.MaxObservations, TickReadMulticall: policy.TickReadMulticall,
		},
		Predecessors: predecessors,
	}
	pool.V3 = nil
	pool.Protocol = domain.PancakeBscLmProtocol
	return nil
}

// The adapter set is part of the reducer generation. Recover a changed LM
// binding through a new baseline with the same pool scope and a qualified head.
func (s *Service) recoverCatalogPancakeLm(ctx context.Context, chain config.Chain, current domain.Snapshot, head domain.BlockRef, selection *RuntimeScopeSelection, cause error) error {
	var change *evm.PancakeLmPointerError
	catalog := s.catalogRuntime[chain.Key]
	if selection == nil || catalog == nil || !errors.As(cause, &change) {
		return cause
	}
	var previous *RuntimeCatalogEntry
	for _, entry := range selection.Frozen.Entries {
		if entry.Config.ID == change.PoolID {
			previous = &entry
			break
		}
	}
	if previous == nil {
		return cause
	}
	source, err := catalog.deployment(previous.Admission.Candidate.Factory)
	if err != nil || source.PancakeBscLm == nil {
		return cause
	}
	owner := s.captureRuntimeOwner(chain)
	if !owner.Valid || owner.Ref != current.Reference || head.Number <= owner.Ref.Block.Number {
		return ingest.ErrFactoryStale
	}
	ref := owner.Ref
	ref.Block = head
	if err := s.ensureRuntimeCatalogAnchor(ctx, chain, ref); err != nil {
		return err
	}
	replacement := catalog.CatalogSnapshot(ingest.CatalogOnline)
	for _, entry := range replacement.Entries {
		if entry.Admission.Candidate == previous.Admission.Candidate {
			old, err := domain.Hash(previous.Config)
			if err != nil {
				return err
			}
			updated, err := domain.Hash(entry.Config)
			if err != nil {
				return err
			}
			if updated == old {
				return cause
			}
			ids := make([]string, 0, len(current.Pools))
			for _, pool := range current.Pools {
				ids = append(ids, pool.PoolID)
			}
			return s.reanchorScopeAt(ctx, chain, false, ids, &head)
		}
	}
	return ingest.ErrFactoryAdmission
}

func matchesCatalogPancakeBscLm(state, admitted *domain.PancakeBscLmState, c *config.PancakeBscLmConfig) bool {
	if state == nil || admitted == nil || state.Ledger.Core == nil || admitted.Ledger.Core == nil || len(state.Predecessors) != len(c.Predecessors) {
		return false
	}
	lm, pin := state.Ledger, c.Ledger
	if lm.Core.Factory != pin.ExpectedFactory || lm.Core.FactoryCodeSHA256 != pin.ExpectedFactoryCodeSHA256 ||
		lm.Core.CodeSHA256 != pin.ExpectedCodeSHA256 || lm.Core.TickSpacing != admitted.Ledger.Core.TickSpacing ||
		lm.Lm.Address != pin.ExpectedLmPool || lm.Lm.CodeSHA256 != pin.ExpectedLmPoolCodeSHA256 ||
		lm.MasterChef.Address != pin.ExpectedMasterChef || lm.MasterChef.CodeSHA256 != pin.ExpectedMasterChefCodeSHA256 ||
		lm.MasterChef.Cake != pin.ExpectedCake || lm.MasterChef.Weth != pin.ExpectedWeth || lm.MasterChef.PositionManager != pin.ExpectedPositionManager ||
		lm.Token0CodeSHA256 != pin.ExpectedToken0CodeSHA256 || lm.Token1CodeSHA256 != pin.ExpectedToken1CodeSHA256 {
		return false
	}
	for i, actual := range state.Predecessors {
		if actual.Address != c.Predecessors[i].Address || actual.CodeSHA256 != c.Predecessors[i].CodeSHA256 {
			return false
		}
	}
	return true
}
