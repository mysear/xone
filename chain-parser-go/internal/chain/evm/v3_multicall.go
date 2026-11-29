package evm

import (
	"context"
	"errors"
	"fmt"
	"strings"

	"xone/chain-parser-go/internal/rpc"
)

const v3MulticallTickLimit = 64

func v3MulticallDeployment(chain string) (address, digest string) {
	switch chain {
	case "evm:8453", "evm:43114":
		return "0xca11bde05977b3631167028862be2a173976ca11", "2756d7c52baee85cacb504f6ee1df7aad6809ac8d94a4a111d76991f90d36d6e"
	case "evm:42161":
		// Arbitrum Multicall2 uses ArbSys to return the L2 execution height.
		return "0x842ec2c7d803033edf55e478f461fc547bc54eb2", "4bd978d40dd68b2ed2d952952ba438f6182afc914ea29c2a2c79d7fa41642152"
	default:
		return "", ""
	}
}

type v3MulticallReader struct {
	client        *rpc.Client
	address, pool string
	anchor        map[string]any
	height        uint64
}

// aggregate((address,bytes)[]) returns the execution height and an ordered bytes array.
func (r v3MulticallReader) readTicks(ctx context.Context, indices []int32, words int) ([][]byte, error) {
	const callWords = 5
	const tickCalldata = "f30dba93"
	count := len(indices)
	var data strings.Builder
	data.WriteString("0x252dba42")
	fmt.Fprintf(&data, "%064x%064x", 32, count)
	for i := range indices {
		fmt.Fprintf(&data, "%064x", 32*(count+callWords*i))
	}
	pool := strings.TrimPrefix(r.pool, "0x")
	for _, index := range indices {
		fmt.Fprintf(&data, "000000000000000000000000%s%064x%064x%s%s%056x", pool, 64, 36, tickCalldata, signedArg(index), 0)
	}
	var result string
	if err := r.client.Call(ctx, "eth_call", []any{map[string]any{"to": r.address, "data": data.String()}, r.anchor}, &result); err != nil {
		return nil, err
	}
	return decodeV3MulticallTicks(result, r.height, count, words)
}

func decodeV3MulticallTicks(result string, height uint64, count, tickWords int) ([][]byte, error) {
	const arrayStart = 3
	entryWords := 1 + tickWords
	raw, err := v3ABIWords(result, arrayStart+count*(1+entryWords))
	if err != nil {
		return nil, err
	}
	matches := func(index int, expected uint64) bool {
		value, err := wordUint(raw[index*32:(index+1)*32], 64)
		return err == nil && value.Uint64() == expected
	}
	if !matches(0, height) || !matches(1, 64) || !matches(2, uint64(count)) {
		return nil, errors.New("V3_TICK_MULTICALL_ANCHOR")
	}
	ticks := make([][]byte, count)
	for i := range ticks {
		offset := count + i*entryWords
		entry := arrayStart + offset
		if !matches(arrayStart+i, uint64(32*offset)) || !matches(entry, uint64(32*tickWords)) {
			return nil, errors.New("V3_TICK_MULTICALL_LAYOUT")
		}
		ticks[i] = raw[(entry+1)*32 : (entry+entryWords)*32]
	}
	return ticks, nil
}
