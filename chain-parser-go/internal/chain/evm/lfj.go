package evm

import (
	"bytes"
	"context"
	"encoding/hex"
	"errors"
	"fmt"
	"math/big"
	"strings"
	"sync/atomic"

	"golang.org/x/sync/errgroup"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

// LFJ V2.1 emits a Swap per processed bin and stores the final bin as active.
func verifyLFJActiveBin(ctx context.Context, receipts []Receipt, pools []domain.Pool) error {
	expected := make(map[string]uint64)
	for _, pool := range pools {
		if pool.Protocol == domain.LfjProtocol && pool.Lfj != nil {
			expected[pool.PoolID] = domain.LfjField(pool.Lfj.Parameters, 232, 24)
		}
	}
	if len(expected) == 0 {
		return nil
	}
	last := make(map[string]uint64)
	for _, receipt := range receipts {
		for _, log := range receipt.Logs {
			if err := ctx.Err(); err != nil {
				return err
			}
			poolID := strings.ToLower(log.Address)
			if _, ok := expected[poolID]; !ok || len(log.Topics) == 0 ||
				!strings.EqualFold(log.Topics[0], lfjV21SwapTopic) {
				continue
			}
			if len(log.Topics) != 3 || !singletonHex(log.Data, 192) {
				return errors.New("LFJ_SWAP_BIN_ABI")
			}
			word, err := hex.DecodeString(log.Data[2:66])
			if err != nil {
				return err
			}
			bin, err := wordUint(word, 24)
			if err != nil {
				return err
			}
			last[poolID] = bin.Uint64()
		}
	}
	for poolID, bin := range last {
		if expected[poolID] != bin {
			return errors.New("LFJ_SWAP_ACTIVE_BIN_MISMATCH")
		}
	}
	return nil
}

func (a *Adapter) readLfj(ctx context.Context, p config.PoolConfig, anchor map[string]any, block domain.BlockRef) (domain.Pool, error) {
	fail := func(code string) (domain.Pool, error) { return domain.Pool{}, errors.New(code) }
	v := p.Lfj
	if v == nil || p.Protocol != domain.LfjProtocol || v.TokenPolicy != "standard" || v.BinStep == 0 || v.BinStep > 65535 || v.MaxBins == 0 || v.MaxBins > 4096 || v.MaxSteps == 0 || v.MaxSteps > 8192 {
		return fail("LFJ_CONFIG")
	}
	for _, address := range []string{p.ID, p.Token0, p.Token1, v.ExpectedImplementation, v.ExpectedFactory} {
		if domain.ValidateEVMAddress(address) != nil || address == domain.SingletonZeroAddress {
			return fail("LFJ_CONFIG_IDENTITY")
		}
	}
	if len(anchor) != 2 || anchor["blockHash"] != block.Hash || anchor["requireCanonical"] != true {
		return fail("LFJ_FIXED_BLOCK_BINDING")
	}
	if v.BinReadTree && !v.SupportsBinTree(a.Chain.Key) {
		return fail("LFJ_BIN_TREE_CONFIG")
	}
	runtime, e := a.verifyCode(ctx, p.ID, v.ExpectedCodeSHA256, anchor)
	if e != nil {
		return domain.Pool{}, e
	}
	// Immutable-args clone emitted by the pinned v2.1.0 factory. Every byte,
	// implementation and immutable token/step argument is bound explicitly.
	expected, e := domain.LfjCloneRuntime(v.ExpectedImplementation, p.Token0, p.Token1, v.BinStep)
	if e != nil || !bytes.Equal(runtime, expected) {
		return fail("LFJ_IMMUTABLE_CLONE")
	}
	for _, identity := range []struct{ address, digest string }{{v.ExpectedImplementation, v.ExpectedImplementationCodeSHA256}, {v.ExpectedFactory, v.ExpectedFactoryCodeSHA256}, {p.Token0, v.ExpectedToken0CodeSHA256}, {p.Token1, v.ExpectedToken1CodeSHA256}} {
		if _, e = a.verifyCode(ctx, identity.address, identity.digest, anchor); e != nil {
			return domain.Pool{}, e
		}
	}
	call := func(to, signature, args string, words int) ([]byte, error) {
		return a.stableCall(ctx, to, singletonSelector(signature)+args, anchor, words)
	}
	scalar := func(to, signature, args string, bits int) (*big.Int, error) {
		raw, e := call(to, signature, args, 1)
		if e != nil {
			return nil, e
		}
		return wordUint(raw, bits)
	}
	addressWord := func(address string) string { return strings.Repeat("0", 24) + address[2:] }
	readSlot := func(index uint64) (domain.Amount, error) {
		raw, e := a.readLfjStorageWord(ctx, p.ID, fmt.Sprintf("0x%x", index), anchor)
		if e != nil {
			return "", e
		}
		return domain.AmountFromBytes(raw)
	}
	for _, identity := range []struct{ signature, address string }{{"getFactory()", v.ExpectedFactory}, {"getTokenX()", p.Token0}, {"getTokenY()", p.Token1}} {
		value, e := scalar(p.ID, identity.signature, "", 160)
		if e != nil {
			return domain.Pool{}, e
		}
		if fmt.Sprintf("0x%040x", value) != identity.address {
			return fail("LFJ_GETTER_IDENTITY")
		}
	}
	step, e := scalar(p.ID, "getBinStep()", "", 16)
	if e != nil {
		return domain.Pool{}, e
	}
	if step.Uint64() != uint64(v.BinStep) {
		return fail("LFJ_BIN_STEP")
	}
	guard, e := readSlot(3)
	if e != nil {
		return domain.Pool{}, e
	}
	if guard != "1" {
		return fail("LFJ_REENTRANCY_STATE")
	}
	parameters, e := readSlot(4)
	if e != nil {
		return domain.Pool{}, e
	}
	reserves, e := readSlot(5)
	if e != nil {
		return domain.Pool{}, e
	}
	fees, e := readSlot(6)
	if e != nil {
		return domain.Pool{}, e
	}
	pool := assembleLfjPool(a.Chain.Key, p, block, parameters, reserves, fees)
	state := pool.Lfj
	raw0, raw1 := state.RawReserve0, state.RawReserve1
	fee0, fee1 := state.ProtocolFees0, state.ProtocolFees1
	active, e := scalar(p.ID, "getActiveId()", "", 24)
	if e != nil {
		return domain.Pool{}, e
	}
	if active.Uint64() != domain.LfjField(parameters, 232, 24) {
		return fail("LFJ_ACTIVE_ID")
	}
	for _, spec := range []struct {
		signature string
		fields    [][2]uint
	}{{"getStaticFeeParameters()", [][2]uint{{0, 16}, {16, 12}, {28, 12}, {40, 14}, {54, 24}, {78, 14}, {92, 20}}}, {"getVariableFeeParameters()", [][2]uint{{112, 20}, {132, 20}, {152, 24}, {176, 40}}}} {
		data, e := call(p.ID, spec.signature, "", len(spec.fields))
		if e != nil {
			return domain.Pool{}, e
		}
		for i, f := range spec.fields {
			value, e := wordUint(data[i*32:(i+1)*32], int(f[1]))
			if e != nil {
				return domain.Pool{}, e
			}
			if value.Uint64() != domain.LfjField(parameters, f[0], f[1]) {
				return fail("LFJ_PARAMETER_GETTER")
			}
		}
	}
	for _, spec := range []struct {
		signature string
		expected  [2]domain.Amount
	}{{"getReserves()", [2]domain.Amount{raw0, raw1}}, {"getProtocolFees()", [2]domain.Amount{fee0, fee1}}} {
		data, e := call(p.ID, spec.signature, "", 2)
		if e != nil {
			return domain.Pool{}, e
		}
		for i, want := range spec.expected {
			value, e := wordUint(data[i*32:(i+1)*32], 128)
			if e != nil {
				return domain.Pool{}, e
			}
			if spec.signature == "getReserves()" {
				fee := fee0
				if i == 1 {
					fee = fee1
				}
				f, _ := domain.ParseAmount(string(fee))
				value.Add(value, f.Big())
			}
			if value.String() != string(want) {
				return fail("LFJ_RESERVE_GETTER")
			}
		}
	}
	for i, token := range []string{p.Token0, p.Token1} {
		actual, e := scalar(token, "balanceOf(address)", addressWord(p.ID), 256)
		if e != nil {
			return domain.Pool{}, e
		}
		want := raw0
		if i == 1 {
			want = raw1
		}
		if actual.String() != string(want) {
			return fail("LFJ_UNSYNCED_TOKEN_BALANCE")
		}
	}
	var multicall *pinnedMulticallReader
	if v.BinReadMulticall {
		if a.Chain.Key != "evm:43114" || !v.ParallelBinTraversal || block.Number == 0 {
			return fail("LFJ_BIN_MULTICALL_CONFIG")
		}
		address, digest := v3MulticallDeployment(a.Chain.Key)
		if _, e = a.verifyCode(ctx, address, digest, anchor); e != nil {
			return domain.Pool{}, fmt.Errorf("LFJ_BIN_MULTICALL_CODE: %w", e)
		}
		multicall = &pinnedMulticallReader{client: a.Client, address: address, pool: p.ID, anchor: anchor, height: block.Number}
	}
	if v.BinReadTree {
		state.Bins, e = a.readLfjIndexedBins(ctx, *multicall, int(v.MaxBins))
	} else {
		state.Bins, e = a.readLfjBins(ctx, p.ID, anchor, int(v.MaxBins), v.ParallelBinTraversal, multicall)
	}
	if e != nil {
		return domain.Pool{}, e
	}
	state.OracleSamples, e = readLfjOracleSamples(parameters, readSlot)
	if e != nil {
		return domain.Pool{}, e
	}
	return pool, pool.Validate()
}

func assembleLfjPool(chain string, p config.PoolConfig, block domain.BlockRef, parameters, reserves, fees domain.Amount) domain.Pool {
	split := func(value domain.Amount) (domain.Amount, domain.Amount) {
		var word [32]byte
		value.Big().FillBytes(word[:])
		return domain.Amount(new(big.Int).SetBytes(word[16:]).String()),
			domain.Amount(new(big.Int).SetBytes(word[:16]).String())
	}
	v := p.Lfj
	raw0, raw1 := split(reserves)
	fee0, fee1 := split(fees)
	state := &domain.LfjState{
		CodeSHA256: v.ExpectedCodeSHA256, Implementation: v.ExpectedImplementation,
		ImplementationCodeSHA256: v.ExpectedImplementationCodeSHA256,
		Factory:                  v.ExpectedFactory, FactoryCodeSHA256: v.ExpectedFactoryCodeSHA256,
		Token0CodeSHA256: v.ExpectedToken0CodeSHA256, Token1CodeSHA256: v.ExpectedToken1CodeSHA256,
		BlockHash: block.Hash, BlockNumber: block.Number, Timestamp: block.TimestampMS / 1000,
		BinStep: v.BinStep, Parameters: parameters, RawReserve0: raw0, RawReserve1: raw1,
		ProtocolFees0: fee0, ProtocolFees1: fee1, MaxBins: v.MaxBins, MaxSteps: v.MaxSteps,
	}
	return domain.Pool{Lfj: state, ChainKey: chain, PoolID: p.ID, Protocol: domain.LfjProtocol, Token0: p.Token0, Token1: p.Token1, Reserve0: "0", Reserve1: "0", FeeNumerator: 0, FeeDenominator: 1000000000000000000, AdapterVersion: domain.LfjAdapter, TokenBehavior: "standard"}
}

func readLfjOracleSamples(parameters domain.Amount, readSlot func(uint64) (domain.Amount, error)) ([]domain.LfjOracle, error) {
	samples := make([]domain.LfjOracle, 0, 2)
	oracle := domain.LfjField(parameters, 216, 16)
	if oracle != 0 {
		sample, e := readSlot(11 + oracle - 1)
		if e != nil {
			return nil, e
		}
		samples = append(samples, domain.LfjOracle{Index: uint32(oracle), Data: sample})
		length := domain.LfjField(sample, 0, 16)
		if length == 0 {
			return nil, errors.New("LFJ_ORACLE_LENGTH")
		}
		next := oracle%length + 1
		if next != oracle {
			sample, e := readSlot(11 + next - 1)
			if e != nil {
				return nil, e
			}
			samples = append(samples, domain.LfjOracle{Index: uint32(next), Data: sample})
		}
	}
	return samples, nil
}

func (a *Adapter) readLfjStorageWord(ctx context.Context, pool, slot string, anchor map[string]any) ([]byte, error) {
	var text string
	if err := a.Client.Call(ctx, "eth_getStorageAt", []any{pool, slot, anchor}, &text); err != nil {
		return nil, err
	}
	if len(text) != 66 || !strings.HasPrefix(text, "0x") {
		return nil, errors.New("LFJ_STORAGE_WORD")
	}
	return hex.DecodeString(text[2:])
}

func (a *Adapter) readLfjBins(ctx context.Context, pool string, anchor map[string]any, limit int, parallel bool, multicall *pinnedMulticallReader) ([]domain.LfjBin, error) {
	const lastID = 0xffffff
	nextSelector := singletonSelector("getNextNonEmptyBin(bool,uint24)")
	binSelector := singletonSelector("getBin(uint24)")
	supplySelector := singletonSelector("totalSupply(uint256)")
	readBin := func(requests context.Context, id uint64) (domain.LfjBin, uint64, uint64, error) {
		word := fmt.Sprintf("%064x", id)
		calls := []multicallView{
			{data: nextSelector[2:] + fmt.Sprintf("%064x", 1) + word, words: 1},
			{data: binSelector[2:] + word, words: 2},
			{data: supplySelector[2:] + word, words: 1},
		}
		var values [][]byte
		var err error
		if multicall != nil {
			calls = append(calls, multicallView{data: nextSelector[2:] + fmt.Sprintf("%064x", 0) + word, words: 1})
			values, err = multicall.read(requests, calls, "LFJ_BIN_MULTICALL")
		} else {
			values = make([][]byte, len(calls))
			for i, call := range calls {
				values[i], err = a.stableCall(requests, pool, "0x"+call.data, anchor, call.words)
				if err != nil {
					break
				}
			}
		}
		if err != nil {
			return domain.LfjBin{}, 0, 0, err
		}
		reverse, err := wordUint(values[0], 24)
		if err != nil {
			return domain.LfjBin{}, 0, 0, err
		}
		bin, err := lfjBinFromWords(uint32(id), values[1], values[2])
		if err != nil {
			return domain.LfjBin{}, 0, 0, err
		}
		var next uint64
		if multicall != nil {
			link, err := wordUint(values[3], 24)
			if err != nil {
				return domain.LfjBin{}, 0, 0, err
			}
			next = link.Uint64()
		}
		return bin, reverse.Uint64(), next, nil
	}
	readLink := func(requests context.Context, side, id uint64) (uint64, error) {
		reply, err := a.stableCall(requests, pool, fmt.Sprintf("%s%064x%064x", nextSelector, side, id), anchor, 1)
		if err != nil {
			return 0, err
		}
		link, err := wordUint(reply, 24)
		if err != nil {
			return 0, err
		}
		return link.Uint64(), nil
	}
	segments := []struct{ start, end uint64 }{{1, lastID}}
	if parallel {
		first, err := readLink(ctx, 0, 0)
		if err != nil {
			return nil, err
		}
		if first == 0 {
			return []domain.LfjBin{}, nil
		}
		last, err := readLink(ctx, 1, lastID)
		if err != nil {
			return nil, err
		}
		if first > last || last >= lastID {
			return nil, errors.New("LFJ_TREE_BUDGET_OR_ORDER")
		}
		segments = segments[:0]
		width := (last - first + 4) / 4
		for start := first; start <= last; start += width {
			segments = append(segments, struct{ start, end uint64 }{start, min(start+width, last+1)})
		}
	}

	type observation struct {
		bin      domain.LfjBin
		previous uint64
	}
	observations := make([][]*observation, len(segments))
	var count atomic.Int32
	group, requests := errgroup.WithContext(ctx)
	// Reserve all traversal slots so reading details cannot block another segment.
	group.SetLimit(len(segments) + 4)
	for index, segment := range segments {
		group.Go(func() error {
			cursor := segment.start - 1
			next, err := readLink(requests, 0, cursor)
			for next != 0 && err == nil {
				if next <= cursor || next >= lastID {
					return errors.New("LFJ_TREE_BUDGET_OR_ORDER")
				}
				if next >= segment.end {
					if index == len(segments)-1 {
						return errors.New("LFJ_TREE_BUDGET_OR_ORDER")
					}
					break
				}
				if count.Add(1) > int32(limit) {
					return errors.New("LFJ_TREE_BUDGET_OR_ORDER")
				}
				cursor = next
				observed := &observation{}
				observations[index] = append(observations[index], observed)
				if multicall != nil {
					observed.bin, observed.previous, next, err = readBin(requests, cursor)
					continue
				}
				id := cursor
				group.Go(func() error {
					bin, reverse, _, err := readBin(requests, id)
					observed.bin, observed.previous = bin, reverse
					return err
				})
				next, err = readLink(requests, 0, cursor)
			}
			return err
		})
	}
	if err := group.Wait(); err != nil {
		return nil, err
	}
	bins := make([]domain.LfjBin, 0, count.Load())
	var previous uint64
	for _, segment := range observations {
		for _, item := range segment {
			if item.previous != previous && !(previous == 0 && item.previous == lastID) {
				return nil, errors.New("LFJ_TREE_REVERSE_LINK")
			}
			bins = append(bins, item.bin)
			previous = uint64(item.bin.ID)
		}
	}
	if parallel && (len(bins) == 0 || uint64(bins[0].ID) != segments[0].start || previous+1 != segments[len(segments)-1].end) {
		return nil, errors.New("LFJ_TREE_BUDGET_OR_ORDER")
	}
	return bins, nil
}
