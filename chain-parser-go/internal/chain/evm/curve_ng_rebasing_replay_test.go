package evm

import (
	"context"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"math/big"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

func TestCurveNGMainnetRebasingMinedExchanges(t *testing.T) {
	endpoint := os.Getenv("XONE_CURVE_NG_ARCHIVE_RPC")
	if endpoint == "" {
		t.Skip("set XONE_CURVE_NG_ARCHIVE_RPC to query the pinned Ethereum blocks")
	}
	pool := curveNGMainnetLinkPool()
	a := Adapter{Client: rpc.New([]string{endpoint}, 40*time.Second, 32<<20),
		Chain: config.Chain{Key: "evm:1", ReceiptsMode: "bulk-auto", Pools: []config.PoolConfig{pool}}}
	traceEndpoint := os.Getenv("XONE_CURVE_NG_TRACE_RPC")
	for _, sample := range []struct {
		name, parentHash, blockHash, txHash string
		block                               uint64
		sell                                int
		requested                           domain.Amount
	}{
		{
			name:       "link-to-stlink",
			parentHash: "0xbaffcc2e2a29c3ab09dd726bd46b954c22686f1d0051bc6a9bd8df4091f19961",
			blockHash:  "0xe1be0f6eb4004aa652c5698d75110b474ce6a70146aabd82cccb8f07d10fec71",
			txHash:     "0x1b1fbfe6759760d81af0490be8185cffcb0ee49cf6f058a3cb2d22fb75133c53",
			block:      26520118,
			sell:       0,
			requested:  "2720717947952837058",
		},
		{
			name:       "stlink-to-link",
			parentHash: "0xa1d5a61dd01fbf6e65c0498a7be58134ff8fe71719eb3bb83ee74f825d7fe2a9",
			blockHash:  "0x1fe4c5727f7b457f0dab3cc2bbacd43174bbaa0189df7f808ca237892279fd0c",
			txHash:     "0x1bce43262b88d1e1ed0b27e0cc6721f46d46ed6deac74ee0be3bbd3f40cd1494",
			block:      26520416,
			sell:       1,
			requested:  "84637813804552321119",
		},
	} {
		t.Run(sample.name, func(t *testing.T) {
			ctx, cancel := context.WithTimeout(context.Background(), 90*time.Second)
			defer cancel()
			parent, before, err := a.ReadState(ctx, fmt.Sprintf("0x%x", sample.block-1), false)
			if err != nil || parent.Hash != sample.parentHash || len(before) != 1 {
				t.Fatalf("source parent %s: %v", parent.Hash, err)
			}
			block, after, err := a.ReadState(ctx, fmt.Sprintf("0x%x", sample.block), false)
			if err != nil || block.Hash != sample.blockHash || block.ParentHash != parent.Hash || len(after) != 1 {
				t.Fatalf("source block %s: %v", block.Hash, err)
			}
			body, err := a.Block(ctx, fmt.Sprintf("0x%x", sample.block))
			if err != nil || body.Hash != sample.blockHash {
				t.Fatalf("receipt block %s: %v", body.Hash, err)
			}
			_, receipts, err := a.ReadQualifiedReceipts(ctx, body, true)
			if err != nil {
				t.Fatal(err)
			}
			input, output, mined := curveNGRebasingExchangeAmounts(t, receipts, pool, sample.txHash, sample.sell, sample.requested)
			beforeShares := curveNGMainnetStLinkShares(t, ctx, &a, pool, parent.Hash)
			afterShares := curveNGMainnetStLinkShares(t, ctx, &a, pool, block.Hash)
			checkCurveNGStLinkShareTransfer(t, beforeShares, afterShares, before[0], after[0], sample.sell, sample.requested, input, output)
			if traceEndpoint != "" {
				tracer := rpc.New([]string{traceEndpoint}, 30*time.Second, 8<<20)
				replayCurveNGMinedEVM(t, ctx, a.Client, tracer, body, receipts, mined)
			}
			if directory := os.Getenv("XONE_CURVE_NG_REBASING_EVIDENCE_DIR"); directory != "" {
				evidence := struct {
					Parent    string        `json:"parent_protobuf_hex"`
					After     string        `json:"after_protobuf_hex"`
					TxHash    string        `json:"transaction_hash"`
					Sell      int           `json:"sell_index"`
					Requested domain.Amount `json:"requested_input"`
					AmountIn  domain.Amount `json:"amount_in"`
					AmountOut domain.Amount `json:"amount_out"`
				}{curveNGMainnetWire(t, parent, before, 1), curveNGMainnetWire(t, block, after, 2), sample.txHash, sample.sell, sample.requested, input, output}
				raw, err := json.MarshalIndent(evidence, "", "  ")
				if err != nil {
					t.Fatal(err)
				}
				if err := os.WriteFile(filepath.Join(directory, "curve_ng_rebasing_"+sample.name+".json"), append(raw, '\n'), 0600); err != nil {
					t.Fatal(err)
				}
			}
			t.Logf("block %d requested %s credited %s sent %s", block.Number, sample.requested, input, output)
		})
	}
}

type curveNGStLinkShares struct {
	pool, total, staked *big.Int
}

func curveNGMainnetStLinkShares(t *testing.T, ctx context.Context, a *Adapter, pool config.PoolConfig, hash string) curveNGStLinkShares {
	t.Helper()
	const implementationSlot = "0x360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc"
	const implementation = "0x431ddda3b9262d6503f86f61ae2b199086bdfe4c"
	const codeSHA256 = "5c90ef359d3d53b0e134b70906345bd65a2abe8adc659608925c2f7df38e2636"
	anchor := map[string]any{"blockHash": hash, "requireCanonical": true}
	var word string
	if err := a.Client.Call(ctx, "eth_getStorageAt", []any{pool.Token1, implementationSlot, anchor}, &word); err != nil {
		t.Fatal(err)
	}
	if word != "0x"+strings.Repeat("0", 24)+implementation[2:] {
		t.Fatalf("unexpected stLINK implementation slot %s", word)
	}
	if _, err := a.verifyCode(ctx, implementation, codeSHA256, anchor); err != nil {
		t.Fatal(err)
	}
	uintCall := func(data string) *big.Int {
		raw, err := a.stableCall(ctx, pool.Token1, data, anchor, 1)
		if err != nil {
			t.Fatal(err)
		}
		value, err := wordUint(raw, 256)
		if err != nil {
			t.Fatal(err)
		}
		return value
	}
	return curveNGStLinkShares{
		pool:   uintCall(singletonSelector("sharesOf(address)") + strings.Repeat("0", 24) + pool.ID[2:]),
		total:  uintCall(singletonSelector("totalShares()")),
		staked: uintCall(singletonSelector("totalStaked()")),
	}
}

func checkCurveNGStLinkShareTransfer(t *testing.T, before, after curveNGStLinkShares, beforePool, afterPool domain.Pool, sell int, requested, input, output domain.Amount) {
	t.Helper()
	if before.total.Sign() <= 0 || before.staked.Sign() <= 0 || before.total.Cmp(after.total) != 0 || before.staked.Cmp(after.staked) != 0 {
		t.Fatal("stLINK exchange requires the same nonzero share ratio across both blocks")
	}
	nominal := output.Big()
	if sell == 1 {
		nominal = requested.Big()
	}
	shares := new(big.Int).Mul(nominal, before.total)
	shares.Quo(shares, before.staked)
	if shares.Sign() == 0 {
		t.Fatal("stLINK transfer rounded to zero shares")
	}
	wantShares := new(big.Int).Sub(before.pool, shares)
	if sell == 1 {
		wantShares.Add(before.pool, shares)
	}
	if wantShares.Cmp(after.pool) != 0 {
		t.Fatalf("stLINK pool shares %s, want %s", after.pool, wantShares)
	}
	balance := func(state curveNGStLinkShares) *big.Int {
		return new(big.Int).Quo(new(big.Int).Mul(state.pool, state.staked), state.total)
	}
	beforeBalance, afterBalance := balance(before), balance(after)
	if beforeBalance.Cmp(beforePool.MultiAsset.CurveNG.LiveBalances[1].Big()) != 0 ||
		afterBalance.Cmp(afterPool.MultiAsset.CurveNG.LiveBalances[1].Big()) != 0 {
		t.Fatal("stLINK balanceOf differs from share conversion")
	}
	if sell == 1 && new(big.Int).Sub(afterBalance, beforeBalance).Cmp(input.Big()) != 0 {
		t.Fatal("stLINK pool credit differs from exchange event")
	}
}

func curveNGRebasingExchangeAmounts(t *testing.T, receipts []Receipt, pool config.PoolConfig, txHash string, sell int, requested domain.Amount) (domain.Amount, domain.Amount, Receipt) {
	t.Helper()
	const exchange = "0x8b3e96f2b889fa771c53c981b40daf005f63f637f1869f707052d15a3dd97140"
	const transfer = "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef"
	word := func(raw []byte) domain.Amount {
		value, err := domain.AmountFromBytes(raw)
		if err != nil {
			t.Fatal(err)
		}
		return value
	}
	buy := 1 - sell
	var input, output domain.Amount
	var mined Receipt
	for _, receipt := range receipts {
		for _, log := range receipt.Logs {
			if log.Address != pool.ID {
				continue
			}
			if mined.TxHash != "" || receipt.TxHash != txHash || receipt.Status != "0x1" || len(log.Topics) != 2 || log.Topics[0] != exchange {
				t.Fatal("expected one successful pinned pool exchange")
			}
			raw, err := hex.DecodeString(strings.TrimPrefix(log.Data, "0x"))
			if err != nil || len(raw) != 128 || word(raw[:32]) != domain.Amount(fmt.Sprint(sell)) || word(raw[64:96]) != domain.Amount(fmt.Sprint(buy)) {
				t.Fatal("unexpected exchange event data or direction", err)
			}
			input, output, mined = word(raw[32:64]), word(raw[96:128]), receipt
		}
	}
	if mined.TxHash == "" || input == "0" || output == "0" {
		t.Fatal("missing nonzero exchange")
	}
	paddedPool := "0x" + strings.Repeat("0", 24) + pool.ID[2:]
	tokens := []string{pool.Token0, pool.Token1}
	var sent, received int
	for _, log := range mined.Logs {
		if len(log.Topics) != 3 || log.Topics[0] != transfer {
			continue
		}
		if (log.Address == tokens[sell] && log.Topics[2] == paddedPool) || (log.Address == tokens[buy] && log.Topics[1] == paddedPool) {
			raw, err := hex.DecodeString(strings.TrimPrefix(log.Data, "0x"))
			if err != nil || len(raw) != 32 {
				t.Fatal("invalid transfer amount", err)
			}
			if log.Address == tokens[sell] && word(raw) == requested {
				sent++
			} else if log.Address == tokens[buy] && word(raw) == output {
				received++
			}
		}
	}
	if sent != 1 || received != 1 {
		t.Fatal("missing unique nominal transfer logs")
	}
	return input, output, mined
}
