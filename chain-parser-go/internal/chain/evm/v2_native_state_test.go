package evm

import (
	"context"
	"fmt"
	"math/big"
	"testing"

	"github.com/ethereum/go-ethereum/common"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

func TestNativeUniswapV2ReadUsesCommittedReservesAndIdentity(t *testing.T) {
	for _, tc := range []struct {
		fault     string
		wantError bool
	}{
		{},
		{fault: "getter-reserves"},
		{fault: "committed-reserves"},
		{fault: "committed-identity", wantError: true},
		{fault: "committed-lock", wantError: true},
		{fault: "committed-forward-map", wantError: true},
		{fault: "committed-reverse-map", wantError: true},
		{fault: "committed-pair-code", wantError: true},
		{fault: "missing-storage", wantError: true},
	} {
		t.Run(tc.fault, func(t *testing.T) {
			f := newV2ProofBankAtFactory(t, tc.fault, config.EthereumUniswapV2Factory)
			a := f.adapter(t, tc.fault)
			a.Chain.UniswapV2StateProof = true
			a.Chain.Pools[0].Protocol = "uniswap-v2"
			ref, pools, err := a.ReadState(context.Background(), fmt.Sprintf("0x%x", f.bank.StateAnchor.Number), true)
			if tc.wantError {
				if err == nil || len(pools) != 0 {
					t.Fatalf("contradictory proof published: %v %v", pools, err)
				}
			} else {
				if err != nil || len(pools) != 1 || ref.Hash != f.bank.StateAnchor.Hash {
					t.Fatalf("verified state missing: %v %v %v", ref, pools, err)
				}
				want0 := f.bank.Pool.Reserve0
				if tc.fault == "committed-reserves" {
					want0 = domain.Amount(new(big.Int).Add(want0.Big(), big.NewInt(1)).String())
				}
				p := pools[0]
				if p.Reserve0 != want0 || p.Reserve1 != f.bank.Pool.Reserve1 || p.V2 == nil || p.V2.Factory != config.EthereumUniswapV2Factory || p.V2.Swap != nil || f.proofReads.Load() != 2 {
					t.Fatalf("wrong proved quote state: %+v, %d proof requests", p, f.proofReads.Load())
				}
			}
			if f.getterReads.Load() != 0 {
				t.Fatal("proved state used a pool getter or fetched code")
			}
		})
	}
}

// Use the shared Pair storage layout and a synthetic header with real trie
// proofs. Deployment admission is checked separately in config and domain.
func TestNativePairSwapReadsProvenClocksAndUnsyncedBalances(t *testing.T) {
	for _, fault := range []string{"", "committed-token-balance", "missing-token-storage", "missing-price", "wrong-anchor"} {
		t.Run(fault, func(t *testing.T) {
			f := newV2ProofBank(t, fault)
			a := f.adapter(t, fault)
			ctx := t.Context()
			block, err := a.Block(ctx, fmt.Sprintf("0x%x", f.bank.StateAnchor.Number))
			if err != nil {
				t.Fatal(err)
			}
			block, _, err = a.ReadQualifiedReceipts(ctx, block, true)
			if err != nil {
				t.Fatal(err)
			}
			reader, err := a.nativeStateReader(ctx, block)
			if err != nil {
				t.Fatal(err)
			}
			p := f.bank.Pool
			batch := accountProofBatch{adapter: a, block: block, ctx: ctx}
			keys := []string{"0x8", "0x9", "0xa"}
			if fault == "missing-price" {
				keys = keys[:2]
			}
			pair, err := batch.read(p.PoolID, keys)
			if err != nil {
				t.Fatal(err)
			}
			packed, err := pair.StorageValue(evmSlotWord(8).Hex())
			if err != nil {
				t.Fatal(err)
			}
			if fault == "wrong-anchor" {
				batch.block.Hash = block.ParentHash
			}
			got, err := batch.readNativePairSwap(reader, pair, p, common.HexToHash(packed))
			if fault != "" && fault != "committed-token-balance" {
				if err == nil || got != nil {
					t.Fatal("incomplete swap accepted", got)
				}
				return
			}
			want := *p.V2.Swap
			want.FactoryCodeSHA256 = ""
			if fault == "committed-token-balance" {
				want.RawBalance0 = domain.Amount(new(big.Int).Add(want.RawBalance0.Big(), big.NewInt(1)).String())
			}
			if err != nil || got == nil || *got != want {
				t.Fatal("unexpected proven swap", err, got, want)
			}
		})
	}
}

func TestNativeSushiV2UsesOriginalArbitrumRegistry(t *testing.T) {
	chain := config.Chain{Key: "evm:42161", Genesis: "0x7ee576b35482195fc49205cec9af72ce14f003b9ae69f6ba0faef4514be8b442",
		BlockIntegrity: ChainNativeCommitmentsV2, NativeProof: &config.NativeProofConfig{}}
	pool := config.PoolConfig{Protocol: "sushiswap-v2", Token0: "0x82af49447d8a07e3bd95bd0d56f35241523fbab1",
		Token1: "0xaf88d065e77c8cc2239327c5edb3a432268e5831", FeeNumerator: 3, FeeDenominator: 1000,
		V2: &config.V2PoolConfig{ExpectedFactory: domain.ArbitrumSushiV2Factory, ExpectedCodeSHA256: domain.ArbitrumSushiV2PairSHA256}}
	deployment, err := nativeV2ProofDeployment(chain, pool)
	if err != nil || deployment.factory != domain.ArbitrumSushiV2Factory || deployment.registrySlot != 3 {
		t.Fatal(deployment, err)
	}
	chain.Genesis = "0x" + fmt.Sprintf("%064x", 1)
	if _, err = nativeV2ProofDeployment(chain, pool); err == nil {
		t.Fatal("accepted a different chain genesis")
	}
}
