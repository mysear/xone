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
	case "evm:1", "evm:56", "evm:137", "evm:8453", "evm:43114":
		return "0xca11bde05977b3631167028862be2a173976ca11", "2756d7c52baee85cacb504f6ee1df7aad6809ac8d94a4a111d76991f90d36d6e"
	case "evm:42161":
		// Arbitrum Multicall2 uses ArbSys to return the L2 execution height.
		return "0x842ec2c7d803033edf55e478f461fc547bc54eb2", "4bd978d40dd68b2ed2d952952ba438f6182afc914ea29c2a2c79d7fa41642152"
	default:
		return "", ""
	}
}

type pinnedMulticallReader struct {
	client        *rpc.Client
	address, pool string
	anchor        map[string]any
	height        uint64
}

type multicallView struct {
	data     string
	words    int
	validate func([]byte) error
}

type v3MulticallReader pinnedMulticallReader

// aggregate((address,bytes)[]) returns the execution height and an ordered bytes array.
func (r v3MulticallReader) readTicks(ctx context.Context, indices []int32, words int) ([][]byte, error) {
	calls := make([]multicallView, len(indices))
	for i, index := range indices {
		calls[i] = multicallView{data: "f30dba93" + signedArg(index), words: words, validate: checkV3TickLiquidity}
	}
	return pinnedMulticallReader(r).read(ctx, calls, "V3_TICK_MULTICALL")
}

func (r pinnedMulticallReader) read(ctx context.Context, calls []multicallView, reason string) ([][]byte, error) {
	var data strings.Builder
	data.WriteString("0x252dba42")
	fmt.Fprintf(&data, "%064x%064x", 32, len(calls))
	offset := len(calls) * 32
	for _, call := range calls {
		fmt.Fprintf(&data, "%064x", offset)
		offset += 96 + (len(call.data)+63)/64*32
	}
	for _, call := range calls {
		fmt.Fprintf(&data, "%064s%064x%064x%s", strings.TrimPrefix(r.pool, "0x"), 64, len(call.data)/2, call.data)
		data.WriteString(strings.Repeat("0", (64-len(call.data)%64)%64))
	}
	var result string
	var values [][]byte
	_, err := rpc.CallValidated(ctx, r.client, "eth_call", []any{map[string]any{"to": r.address, "data": data.String()}, r.anchor}, &result, func(candidate *string) error {
		var decodeErr error
		values, decodeErr = decodePinnedMulticall(*candidate, r.height, calls, reason)
		return decodeErr
	})
	if err != nil {
		if errors.Is(err, rpc.ErrResponseLimit) && len(calls) > 1 {
			middle := len(calls) / 2
			first, err := r.read(ctx, calls[:middle], reason)
			if err != nil {
				return nil, err
			}
			second, err := r.read(ctx, calls[middle:], reason)
			if err != nil {
				return nil, err
			}
			return append(first, second...), nil
		}
		return nil, err
	}
	return values, nil
}

func decodePinnedMulticall(result string, height uint64, calls []multicallView, reason string) ([][]byte, error) {
	const arrayStart = 3
	count := len(calls)
	totalWords := arrayStart + 2*count
	for _, call := range calls {
		totalWords += call.words
	}
	raw, err := v3ABIWords(result, totalWords)
	if err != nil {
		return nil, err
	}
	matches := func(index int, expected uint64) bool {
		value, err := wordUint(raw[index*32:(index+1)*32], 64)
		return err == nil && value.Uint64() == expected
	}
	if !matches(0, height) || !matches(1, 64) || !matches(2, uint64(count)) {
		return nil, errors.New(reason + "_ANCHOR")
	}
	values := make([][]byte, count)
	offset := count
	for i, call := range calls {
		entry := arrayStart + offset
		if !matches(arrayStart+i, uint64(32*offset)) || !matches(entry, uint64(32*call.words)) {
			return nil, errors.New(reason + "_LAYOUT")
		}
		values[i] = raw[(entry+1)*32 : (entry+1+call.words)*32]
		if call.validate != nil {
			if err := call.validate(values[i]); err != nil {
				return nil, err
			}
		}
		offset += 1 + call.words
	}
	return values, nil
}
