package evm

import (
	"context"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"os"
	"strings"
	"testing"
	"time"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

func TestCurveNGMainnetErc4626MinedExchange(t *testing.T) {
	endpoint := os.Getenv("XONE_CURVE_NG_ARCHIVE_RPC")
	traceEndpoint := os.Getenv("XONE_CURVE_NG_TRACE_RPC")
	if endpoint == "" || traceEndpoint == "" {
		t.Skip("set the Curve NG archive and trace RPC endpoints to replay the mined exchange")
	}
	const blockNumber = 26519703
	const blockHash = "0xa98945c8d3b98579d10db0cbcc21d45b559085e1769abdcb1b2fba3e5cc8a6e4"
	const parentHash = "0x89f81db3d07da0a818bd4f6f6adefc4b8a04c6d7043e47287597fcf72001b924"
	const swapHash = "0xdaa19b8c4910dde5fcc0dee225a020b18659d67f1de0c9a589fd4f9c8bc35b20"
	const poolID = "0x744793b5110f6ca9cc7cdfe1ce16677c3eb192ef"
	const dola = "0x865377367054516e17014ccded1e7d814edc9ce4"
	const susde = "0x9d39a5de30e57443bff2a8307a4256c8797a3497"
	pool := config.PoolConfig{
		ID: poolID, Protocol: "curve-stableswap-ng", Token0: dola, Token1: susde,
		FeeNumerator: 1_000_000, FeeDenominator: 10_000_000_000,
		MultiAsset: &config.MultiAssetConfig{
			ExpectedCodeSHA256: "db18ae0a999d7494ce4ab5e52573666d8f3d1967f29cec3d6435475cb7641955",
			TokenPolicy:        "standard-no-bpt",
			Tokens: []config.MultiTokenConfig{
				{Token: dola, ExpectedCodeSHA256: "2091270c3e0c6edc3228f256579859a705d747b8dd5785ddf6184daaf9ea293a"},
				{Token: susde, ExpectedCodeSHA256: "4ef7631314ff56c84fc45b5bbff1d2ee56a6ce1746d9f494bad8939822ecb0e7",
					CurveNGErc4626: &config.CurveNGErc4626Config{
						UnderlyingToken: "0x4c9edd5852cd905f086c759e8383e09bff1e68b3", UnderlyingCodeSHA256: "e496966ae06cccbbab0d5b90f79b52d954778b10ecc8ea2a16f287ce602c06a6",
					}},
			},
		},
	}
	ctx, cancel := context.WithTimeout(context.Background(), 90*time.Second)
	defer cancel()
	adapter := Adapter{Client: rpc.New([]string{endpoint}, 45*time.Second, 32<<20),
		Chain: config.Chain{Key: "evm:1", ReceiptsMode: "bulk-auto", Pools: []config.PoolConfig{pool}}}
	parent, before, err := adapter.ReadState(ctx, fmt.Sprintf("0x%x", blockNumber-1), false)
	if err != nil || parent.Hash != parentHash || len(before) != 1 {
		t.Fatalf("source parent %s: %v", parent.Hash, err)
	}
	block, after, err := adapter.ReadState(ctx, fmt.Sprintf("0x%x", blockNumber), false)
	if err != nil || block.Hash != blockHash || block.ParentHash != parentHash || len(after) != 1 {
		t.Fatalf("source block %s: %v", block.Hash, err)
	}
	body, err := adapter.Block(ctx, fmt.Sprintf("0x%x", blockNumber))
	if err != nil || body.Hash != blockHash {
		t.Fatalf("receipt block %s: %v", body.Hash, err)
	}
	_, receipts, err := adapter.ReadQualifiedReceipts(ctx, body, true)
	if err != nil {
		t.Fatal(err)
	}
	const exchangeTopic = "0x8b3e96f2b889fa771c53c981b40daf005f63f637f1869f707052d15a3dd97140"
	const transferTopic = "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef"
	var swap Log
	var receipt Receipt
	exchanges := 0
	for _, row := range receipts {
		for _, log := range row.Logs {
			if log.Address == poolID {
				exchanges++
				swap, receipt = log, row
			}
		}
	}
	if exchanges != 1 || receipt.TxHash != swapHash || receipt.Status != "0x1" ||
		len(swap.Topics) != 2 || swap.Topics[0] != exchangeTopic {
		t.Fatal("expected the pinned exchange as the only pool event")
	}
	raw, err := hex.DecodeString(strings.TrimPrefix(swap.Data, "0x"))
	if err != nil || len(raw) != 128 {
		t.Fatal("exchange event ABI", err)
	}
	amount := func(word []byte) domain.Amount {
		value, err := domain.AmountFromBytes(word)
		if err != nil {
			t.Fatal(err)
		}
		return value
	}
	input, output := amount(raw[32:64]), amount(raw[96:128])
	if amount(raw[:32]) != "0" || amount(raw[64:96]) != "1" || input == "0" || output == "0" {
		t.Fatal("unexpected exchange direction or amounts")
	}
	var sent, received int
	paddedPool := "0x" + strings.Repeat("0", 24) + poolID[2:]
	for _, log := range receipt.Logs {
		if len(log.Topics) != 3 || log.Topics[0] != transferTopic {
			continue
		}
		if log.Address == dola && log.Topics[2] == paddedPool {
			delta, err := hex.DecodeString(strings.TrimPrefix(log.Data, "0x"))
			if err != nil || amount(delta) != input {
				t.Fatal("pool input transfer differs from event")
			}
			sent++
		}
		if log.Address == susde && log.Topics[1] == paddedPool {
			delta, err := hex.DecodeString(strings.TrimPrefix(log.Data, "0x"))
			if err != nil || amount(delta) != output {
				t.Fatal("pool output transfer differs from event")
			}
			received++
		}
	}
	if sent != 1 || received != 1 {
		t.Fatal("missing unique transfer logs")
	}
	type callFrame struct {
		From   string      `json:"from"`
		To     string      `json:"to"`
		Type   string      `json:"type"`
		Input  string      `json:"input"`
		Output string      `json:"output"`
		Error  string      `json:"error"`
		Calls  []callFrame `json:"calls"`
	}
	var trace callFrame
	tracer := rpc.New([]string{traceEndpoint}, 30*time.Second, 8<<20)
	if err := tracer.Call(ctx, "debug_traceTransaction", []any{swapHash, map[string]string{"tracer": "callTracer"}}, &trace); err != nil {
		t.Fatal(err)
	}
	postRate := after[0].MultiAsset.CurveNG.Erc4626Rates
	if len(postRate) != 1 || postRate[0].TokenIndex != 1 {
		t.Fatal("missing execution asset rate")
	}
	conversion := singletonSelector("convertToAssets(uint256)") + fmt.Sprintf("%064x", curveNGPower10(18))
	rateCalls := 0
	var checkRate func(callFrame)
	checkRate = func(frame callFrame) {
		if frame.Type == "STATICCALL" && frame.From == poolID && frame.To == susde && frame.Input == conversion {
			raw, err := hex.DecodeString(strings.TrimPrefix(frame.Output, "0x"))
			if err != nil || frame.Error != "" || amount(raw) != postRate[0].ConvertedAssets {
				t.Fatal("block rate differs from the actual in-transaction conversion")
			}
			rateCalls++
		}
		for _, child := range frame.Calls {
			checkRate(child)
		}
	}
	checkRate(trace)
	if rateCalls != 1 {
		t.Fatal("missing unique in-transaction conversion")
	}
	replayCurveNGMinedEVM(t, ctx, adapter.Client, tracer, body, receipts, receipt)
	evidence := struct {
		Parent    string        `json:"parent_protobuf_hex"`
		After     string        `json:"after_protobuf_hex"`
		TxHash    string        `json:"transaction_hash"`
		AmountIn  domain.Amount `json:"amount_in"`
		AmountOut domain.Amount `json:"amount_out"`
	}{
		curveNGMainnetWire(t, parent, before, 1), curveNGMainnetWire(t, block, after, 2),
		swapHash, input, output,
	}
	if destination := os.Getenv("XONE_CURVE_NG_REPLAY_OUTPUT"); destination != "" {
		raw, err := json.MarshalIndent(evidence, "", "  ")
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(destination, append(raw, '\n'), 0600); err != nil {
			t.Fatal(err)
		}
	}
	t.Logf("block %d transaction %s sent %s received %s", block.Number, swapHash, input, output)
}
