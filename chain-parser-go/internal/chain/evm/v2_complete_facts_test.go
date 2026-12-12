package evm

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"strings"
	"testing"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

func TestNativeV2QuietTransitionBindsPersistedStatePerPair(t *testing.T) {
	chain := config.Chain{Key: "evm:1", BlockIntegrity: ChainNativeCommitmentsV2}
	pool := func(id string) domain.Pool {
		return domain.Pool{PoolID: id, Protocol: domain.V2CompleteProtocol, Reserve0: "100", Reserve1: "200",
			V2: &domain.V2State{Swap: &domain.V2SwapState{RawBalance0: "100", RawBalance1: "200",
				BlockTimestampLast: 10, Price0CumulativeLast: "30", Price1CumulativeLast: "40"}}}
	}
	parent := []domain.Pool{pool("pair"), pool("other")}
	for _, tc := range []struct {
		name   string
		change func(*domain.Pool)
		want   string
	}{
		{"donation and bank progress", func(p *domain.Pool) {
			p.V2.Swap.RawBalance0 = "111"
			p.V2.Swap.BankBlockNumber++
		}, ""},
		{"reserve", func(p *domain.Pool) { p.Reserve0 = "111" }, "V2_COMPLETE_RESERVES_CHANGED_WITHOUT_SYNC"},
		{"reserve timestamp", func(p *domain.Pool) { p.V2.Swap.BlockTimestampLast++ }, "V2_COMPLETE_CLOCK_CHANGED_WITHOUT_SYNC"},
		{"price accumulator", func(p *domain.Pool) { p.V2.Swap.Price1CumulativeLast = "41" }, "V2_COMPLETE_CLOCK_CHANGED_WITHOUT_SYNC"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			child := []domain.Pool{pool("pair"), pool("other"), pool("new")}
			tc.change(&child[0])
			facts := domain.FactBlock{Liquidity: []domain.LiquidityFact{{Kind: "SYNC", PoolID: "other"}}}
			err := VerifyNativeV2QuietTransition(chain, parent, child, facts)
			if (tc.want == "" && err != nil) || (tc.want != "" && (err == nil || err.Error() != tc.want)) {
				t.Fatalf("error = %v, want %q", err, tc.want)
			}
			facts.Liquidity = append(facts.Liquidity, domain.LiquidityFact{Kind: "SYNC", PoolID: "pair"})
			if err = VerifyNativeV2QuietTransition(chain, parent, child, facts); err != nil {
				t.Fatalf("Sync-covered transition belongs to the positive event validator: %v", err)
			}
		})
	}
}

func TestNativeV2WindowBindsQuietPinnedReservePools(t *testing.T) {
	tests := []struct {
		chain, protocol, factory, codeHash string
		fee, denominator                   uint64
	}{
		{"evm:1", "uniswap-v2", config.EthereumUniswapV2Factory, domain.V2CompletePairCodeSHA256, 3, 1000},
		{"evm:56", "pancake-v2", config.BNBSmartChainPancakeV2Factory, config.PancakeV2PairCodeSHA256, 25, 10000},
		{"evm:42161", "sushiswap-v2", domain.ArbitrumSushiV2Factory, domain.ArbitrumSushiV2PairSHA256, 3, 1000},
	}
	for _, tc := range tests {
		t.Run(tc.protocol, func(t *testing.T) {
			poolConfig := config.PoolConfig{
				ID: "0x0000000000000000000000000000000000000010", Protocol: tc.protocol,
				Token0: "0x0000000000000000000000000000000000000001", Token1: "0x0000000000000000000000000000000000000002",
				FeeNumerator: tc.fee, FeeDenominator: tc.denominator,
				V2: &config.V2PoolConfig{ExpectedFactory: tc.factory, ExpectedCodeSHA256: tc.codeHash},
			}
			chain := config.Chain{Key: tc.chain, BlockIntegrity: ChainNativeCommitmentsV2, Pools: []config.PoolConfig{poolConfig}}
			if tc.protocol == "sushiswap-v2" {
				chain.Genesis = "0x7ee576b35482195fc49205cec9af72ce14f003b9ae69f6ba0faef4514be8b442"
				chain.SushiV2Journal = true
				chain.NativeProof = new(config.NativeProofConfig)
			}
			parent := domain.Pool{
				ChainKey: tc.chain, PoolID: poolConfig.ID, Protocol: tc.protocol,
				Token0: poolConfig.Token0, Token1: poolConfig.Token1, Reserve0: "100", Reserve1: "200",
				V2: &domain.V2State{Factory: tc.factory, CodeSHA256: tc.codeHash},
			}
			child := parent
			child.Reserve0 = "101"
			facts := []domain.FactBlock{{Liquidity: []domain.LiquidityFact{{Kind: "SYNC", PoolID: "different-pair"}}}, {}}
			verify := func(chain config.Chain, child domain.Pool) error {
				return VerifyNativePoolTransitions(chain, []domain.Pool{parent}, []domain.Pool{child}, facts)
			}
			if err := verify(chain, parent); err != nil {
				t.Fatalf("unchanged reserves: %v", err)
			}
			if err := verify(chain, child); err == nil || err.Error() != "V2_NATIVE_RESERVES_CHANGED_WITHOUT_SYNC" {
				t.Fatalf("changed reserves with unrelated Sync: %v", err)
			}
			if err := VerifyNativeV2QuietTransition(chain, []domain.Pool{parent}, []domain.Pool{child}, facts[0]); err != nil {
				t.Fatalf("old repair format must retain its original scope: %v", err)
			}
			if chain.SushiV2Journal {
				withoutJournal := chain
				withoutJournal.SushiV2Journal = false
				if err := verify(withoutJournal, child); err != nil {
					t.Fatalf("disabled Sushi decoder supplies no complete Sync evidence: %v", err)
				}
			}
			facts[0].Liquidity = append(facts[0].Liquidity, domain.LiquidityFact{Kind: "SYNC", PoolID: child.PoolID})
			if err := verify(chain, child); err != nil {
				t.Fatalf("Sync in an earlier member of the window: %v", err)
			}
		})
	}
}

func TestNativeV2WindowBindsPinnedOPStackReservesIndependentlyOfFees(t *testing.T) {
	for _, tc := range []struct{ chain, genesis, variant string }{
		{"evm:8453", "0xf712aa9241cc24369b143cf6dce85f0902a9731e70d66818a3a5845b296c73dd", "-volatile"},
		{"evm:10", "0x7ca38a1916c42007829c55e69d3e9a73265554b586a499015373241b8a3fa48b", "-stable"},
	} {
		t.Run(tc.chain, func(t *testing.T) {
			chain := config.Chain{
				Key: tc.chain, Genesis: tc.genesis, BlockIntegrity: ChainNativeCommitmentsV2,
				OPStackSwapJournal: true, NativeProof: new(config.NativeProofConfig),
			}
			deployment, ok := chain.OPStackV2ProofDeployment()
			if !ok {
				t.Fatal("fixture must use a pinned OP Stack deployment")
			}
			pool := domain.Pool{
				ChainKey: tc.chain, PoolID: "0x0000000000000000000000000000000000000010",
				Protocol: deployment.Version + tc.variant,
				Token0:   "0x0000000000000000000000000000000000000001", Token1: "0x0000000000000000000000000000000000000002",
				Reserve0: "100", Reserve1: "200", FeeNumerator: 20,
				Stable: &domain.StableState{
					CodeSHA256: deployment.CloneSHA256, Factory: deployment.Factory, FactoryCodeSHA256: deployment.FactorySHA256,
					Implementation: deployment.Implementation, ImplementationCodeSHA256: deployment.ImplementationSHA256,
				},
			}
			chain.Pools = []config.PoolConfig{{
				ID: pool.PoolID, Protocol: pool.Protocol, Token0: pool.Token0, Token1: pool.Token1,
				Stable: &config.StablePoolConfig{
					ExpectedCodeSHA256: deployment.CloneSHA256, ExpectedFactory: deployment.Factory, ExpectedFactoryCodeSHA256: deployment.FactorySHA256,
					ExpectedImplementation: deployment.Implementation, ExpectedImplementationCodeSHA256: deployment.ImplementationSHA256,
				},
			}}
			child := pool
			child.FeeNumerator = 30
			facts := []domain.FactBlock{{}}
			if err := VerifyNativePoolTransitions(chain, []domain.Pool{pool}, []domain.Pool{child}, facts); err != nil {
				t.Fatalf("a factory fee change does not change stored reserves: %v", err)
			}
			child.Reserve1 = "205"
			err := VerifyNativePoolTransitions(chain, []domain.Pool{pool}, []domain.Pool{child}, facts)
			if err == nil || err.Error() != "V2_NATIVE_RESERVES_CHANGED_WITHOUT_SYNC" {
				t.Fatalf("a pinned pool's stored reserves changed without Sync: %v", err)
			}
		})
	}
}

func TestV2CompleteOriginalSwapFactsKeepBothDonatedInputs(t *testing.T) {
	raw, e := os.ReadFile("../../../test/contracts/v2-complete.json")
	if e != nil {
		t.Fatal(e)
	}
	var bank struct {
		Cases []struct {
			Name     string      `json:"name"`
			Pool     domain.Pool `json:"pool"`
			Evidence struct {
				Receipt Receipt  `json:"receipt"`
				Header  RawBlock `json:"execution_block_header"`
			} `json:"evidence"`
			Expected struct {
				Status string      `json:"status"`
				After  domain.Pool `json:"pool_after"`
				Event  *struct {
					Amount0In  domain.Amount `json:"amount0_in"`
					Amount1In  domain.Amount `json:"amount1_in"`
					Amount0Out domain.Amount `json:"amount0_out"`
					Amount1Out domain.Amount `json:"amount1_out"`
				} `json:"swap_event"`
			} `json:"expected"`
		} `json:"cases"`
		Reference struct {
			Transactions []struct {
				Purpose string  `json:"purpose"`
				Receipt Receipt `json:"receipt"`
			} `json:"transactions"`
		} `json:"reference"`
	}
	if e = json.Unmarshal(raw, &bank); e != nil {
		t.Fatal(e)
	}
	success, rejected := 0, 0
	for _, c := range bank.Cases {
		ref, e := blockReference(c.Pool.ChainKey, c.Evidence.Header)
		if e != nil {
			t.Fatal(e)
		}
		p := config.PoolConfig{ID: c.Pool.PoolID, Protocol: domain.V2CompleteProtocol, Token0: c.Pool.Token0, Token1: c.Pool.Token1,
			V2: &config.V2PoolConfig{ExpectedCodeSHA256: domain.V2CompletePairCodeSHA256}}
		before := Receipt{Logs: []Log{{Address: p.ID, Topics: []string{v2SyncTopic},
			Data: fmt.Sprintf("0x%064x%064x", c.Pool.Reserve0.Big(), c.Pool.Reserve1.Big())}}}
		if err := verifyCompleteV2ReceiptTransitions(t.Context(), config.Chain{Pools: []config.PoolConfig{p}}, []Receipt{before}, []Receipt{c.Evidence.Receipt}); err != nil {
			t.Fatalf("original V2 receipt transition %s: %v", c.Name, err)
		}
		facts, e := DecodeSwapFacts(ref, []Receipt{c.Evidence.Receipt}, []config.PoolConfig{p})
		if e != nil {
			t.Fatal(e)
		}
		if c.Expected.Status == "revert" {
			if len(facts) != 0 {
				t.Fatal("reverted swap fabricated facts", c.Name)
			}
			rejected++
			continue
		}
		if len(facts) != 1 || c.Expected.Event == nil {
			t.Fatalf("original complete swap fact missing %s count=%d", c.Name, len(facts))
		}
		actual, expected := facts[0], c.Expected.Event
		if actual.Amount0In != expected.Amount0In || actual.Amount1In != expected.Amount1In || actual.Amount0Out != expected.Amount0Out || actual.Amount1Out != expected.Amount1Out {
			t.Fatal("raw Swap amounts changed", c.Name)
		}
		if actual.EventID != domain.SwapEventID(ref, actual.TxIndex, actual.LogIndex) {
			t.Fatal("wrong source event identity")
		}
		if c.Name == "sync-0-to-1" {
			clock := c.Expected.After.V2.Swap
			clock.BankBlockHash = ref.Hash
			clock.BankUnixTimestamp = ref.TimestampMS / 1000
			logs := qualifiedLogStream([]Receipt{c.Evidence.Receipt})
			if err := verifyPairReserveEvents(t.Context(), logs, []domain.Pool{c.Expected.After}); err != nil {
				t.Fatal(err)
			}
			clock.BlockTimestampLast++
			if err := verifyPairReserveEvents(t.Context(), logs, []domain.Pool{c.Expected.After}); err == nil || err.Error() != "V2_SYNC_TIMESTAMP_MISMATCH" {
				t.Fatalf("stale Sync clock was accepted: %v", err)
			}
		}
		if c.Name == "donate-both-0-to-1" {
			broken := c.Evidence.Receipt
			broken.Logs = append([]Log(nil), broken.Logs...)
			for i, log := range broken.Logs {
				if precedingPairSync(log, p.ID) {
					broken.Logs[i].Address = c.Pool.Token0
				}
			}
			if err := verifyCompleteV2ReceiptTransitions(t.Context(), config.Chain{Pools: []config.PoolConfig{p}}, []Receipt{before, broken}); err == nil || err.Error() != "V2_COMPLETE_EVENT_SYNC_REQUIRED" {
				t.Fatalf("another contract's Sync was accepted: %v", err)
			}
		}
		success++
	}
	if success != 20 || rejected != 4 {
		t.Fatal("native fact inventory", success, rejected)
	}
	for _, tx := range bank.Reference.Transactions {
		if tx.Purpose != "ordinary:mint" {
			continue
		}
		p := config.PoolConfig{ID: bank.Cases[0].Pool.PoolID, Protocol: domain.V2CompleteProtocol,
			V2: &config.V2PoolConfig{ExpectedCodeSHA256: domain.V2CompletePairCodeSHA256}}
		if err := verifyCompleteV2ReceiptTransitions(t.Context(), config.Chain{Pools: []config.PoolConfig{p}}, []Receipt{tx.Receipt}); err != nil {
			t.Fatalf("original Pair mint: %v", err)
		}
		return
	}
	t.Fatal("original Pair mint receipt missing")
}

func TestPancakeV2CompleteReceiptFeeAndQuietClock(t *testing.T) {
	pair := "0x" + strings.Repeat("12", 20)
	cfg := config.PoolConfig{ID: pair, Protocol: "pancake-v2", FeeNumerator: 25, FeeDenominator: 10000,
		Token0: "0x" + strings.Repeat("22", 20), Token1: "0x" + strings.Repeat("33", 20),
		V2: &config.V2PoolConfig{ExpectedFactory: config.BNBSmartChainPancakeV2Factory, ExpectedCodeSHA256: config.PancakeV2PairCodeSHA256}}
	chain := config.Chain{Key: "evm:56", BlockIntegrity: ChainNativeCommitmentsV2, PancakeV2StateProof: true, PancakeV2SwapState: true, Pools: []config.PoolConfig{cfg}}
	sync := func(a, b uint64) Log {
		return Log{Address: pair, Topics: []string{v2SyncTopic}, Data: fmt.Sprintf("0x%064x%064x", a, b)}
	}
	for _, out := range []uint64{9876, 9877} {
		swap := Log{Address: pair, Topics: []string{V2SwapTopic, pairZeroTopic, pairZeroTopic},
			Data: fmt.Sprintf("0x%064x%064x%064x%064x", 10000, 0, 0, out)}
		receipts := []Receipt{{Logs: []Log{sync(1000000, 1000000), sync(1010000, 1000000-out), swap}}}
		err := verifyReceiptPoolTransitions(t.Context(), chain, receipts)
		if out == 9876 && err != nil || out == 9877 && (err == nil || err.Error() != "V2_COMPLETE_SWAP_INVARIANT") {
			t.Fatal(out, err)
		}
	}
	parent := domain.Pool{ChainKey: chain.Key, PoolID: cfg.ID, Protocol: cfg.Protocol, Token0: cfg.Token0, Token1: cfg.Token1,
		V2: &domain.V2State{Factory: cfg.V2.ExpectedFactory, CodeSHA256: cfg.V2.ExpectedCodeSHA256, Swap: &domain.V2SwapState{}}}
	child := parent.Clone()
	child.V2.Swap.RawBalance1 = "123"
	if err := verifyNativeV2Window(chain, []domain.Pool{parent}, []domain.Pool{child}, []domain.FactBlock{{}}); err != nil {
		t.Fatal(err)
	}
	child.V2.Swap.BlockTimestampLast++
	if err := verifyNativeV2Window(chain, []domain.Pool{parent}, []domain.Pool{child}, []domain.FactBlock{{}}); err == nil || err.Error() != "V2_COMPLETE_CLOCK_CHANGED_WITHOUT_SYNC" {
		t.Fatal("unobserved clock change accepted", err)
	}
}

func TestV2CompleteReceiptTransitionsRejectImpossibleSwap(t *testing.T) {
	pair := "0x" + strings.Repeat("12", 20)
	pools := []config.PoolConfig{{ID: pair, Protocol: domain.V2CompleteProtocol,
		V2: &config.V2PoolConfig{ExpectedCodeSHA256: domain.V2CompletePairCodeSHA256}}}
	sync := func(a, b uint64) Log {
		return Log{Address: pair, Topics: []string{v2SyncTopic}, Data: fmt.Sprintf("0x%064x%064x", a, b)}
	}
	party := "0x" + strings.Repeat("00", 12) + strings.Repeat("ab", 20)
	swap := Log{Address: pair, Topics: []string{V2SwapTopic, party, party}}
	before := Receipt{Logs: []Log{sync(1000, 1000)}}
	for _, test := range []struct {
		reported uint64
		want     string
	}{
		{2, "V2_COMPLETE_SWAP_RESERVE_DELTA"},
		{1, "V2_COMPLETE_SWAP_INVARIANT"},
	} {
		swap.Data = fmt.Sprintf("0x%064x%064x%064x%064x", test.reported, 0, 0, 50)
		after := Receipt{Logs: []Log{sync(1001, 950), swap}}
		err := verifyCompleteV2ReceiptTransitions(context.Background(), config.Chain{Pools: pools}, []Receipt{before, after})
		if err == nil || err.Error() != test.want {
			t.Fatalf("input %d: want %s, got %v", test.reported, test.want, err)
		}
	}
}

func TestV2CompleteReceiptTransitionsBindLiquidityToSyncAndLPEvents(t *testing.T) {
	pair := "0x" + strings.Repeat("12", 20)
	chain := config.Chain{Pools: []config.PoolConfig{{ID: pair, Protocol: domain.V2CompleteProtocol,
		V2: &config.V2PoolConfig{ExpectedCodeSHA256: domain.V2CompletePairCodeSHA256}}}}
	party := "0x" + strings.Repeat("00", 12) + strings.Repeat("ab", 20)
	withAmounts := func(topics []string, a, b uint64) Log {
		return Log{Address: pair, Topics: topics, Data: fmt.Sprintf("0x%064x%064x", a, b)}
	}
	withLP := func(from, to string) Log {
		return Log{Address: pair, Topics: []string{pairLPTransferTopic, from, to}, Data: fmt.Sprintf("0x%064x", 2)}
	}
	before := Receipt{Logs: []Log{withAmounts([]string{v2SyncTopic}, 1000, 2000)}}
	mintLP := withLP(pairZeroTopic, party)
	mint := withAmounts([]string{pairMintTopic, party}, 100, 200)
	mintSync := withAmounts([]string{v2SyncTopic}, 1100, 2200)
	burnLP := withLP("0x"+strings.Repeat("00", 12)+pair[2:], pairZeroTopic)
	burn := withAmounts([]string{pairBurnTopic, party, party}, 3000, 4000)
	burnSync := withAmounts([]string{v2SyncTopic}, 1300, 2300)
	badMint := withAmounts(mint.Topics, 99, 200)
	zeroBurn := withAmounts(burn.Topics, 3000, 0)
	oversizedBurn := Log{Address: pair, Topics: burn.Topics, Data: "0x" + strings.Repeat("f", 128)}
	for _, tc := range []struct {
		name     string
		receipts []Receipt
		want     string
	}{
		{"mint and burn with unsynced balance", []Receipt{before, {Logs: []Log{mintLP, mintSync, mint, burnLP, burnSync, burn}}}, ""},
		{"mint amount differs from reserve delta", []Receipt{before, {Logs: []Log{mintLP, mintSync, badMint}}}, "V2_COMPLETE_MINT_RESERVE_DELTA"},
		{"mint missing LP event", []Receipt{before, {Logs: []Log{mintSync, mint}}}, "V2_COMPLETE_LP_MINT_REQUIRED"},
		{"burn transfer from another receipt", []Receipt{{Logs: []Log{burnLP}}, {Logs: []Log{burnSync, burn}}}, "V2_COMPLETE_LP_BURN_REQUIRED"},
		{"burn transfer used at an earlier sync", []Receipt{{Logs: []Log{burnLP, burnSync, burnSync, burn}}}, "V2_COMPLETE_LP_BURN_REQUIRED"},
		{"burn has zero amount", []Receipt{{Logs: []Log{burnLP, burnSync, zeroBurn}}}, "V2_COMPLETE_LIQUIDITY_AMOUNTS"},
		{"burn multiplication would overflow", []Receipt{{Logs: []Log{burnLP, burnSync, oversizedBurn}}}, "V2_COMPLETE_BURN_AMOUNT_OVERFLOW"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			err := verifyReceiptPoolTransitions(t.Context(), chain, tc.receipts)
			if tc.want == "" {
				if err != nil {
					t.Fatal(err)
				}
			} else if err == nil || err.Error() != tc.want {
				t.Fatalf("want %s, got %v", tc.want, err)
			}
		})
	}
}
