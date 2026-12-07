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
		if err := verifyCompleteV2ReceiptTransitions(t.Context(), []config.PoolConfig{p}, []Receipt{before}, []Receipt{c.Evidence.Receipt}); err != nil {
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
			if err := verifyCompleteV2ReceiptTransitions(t.Context(), []config.PoolConfig{p}, []Receipt{before, broken}); err == nil || err.Error() != "V2_COMPLETE_EVENT_SYNC_REQUIRED" {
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
		if err := verifyCompleteV2ReceiptTransitions(t.Context(), []config.PoolConfig{p}, []Receipt{tx.Receipt}); err != nil {
			t.Fatalf("original Pair mint: %v", err)
		}
		return
	}
	t.Fatal("original Pair mint receipt missing")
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
		err := verifyCompleteV2ReceiptTransitions(context.Background(), pools, []Receipt{before, after})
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
