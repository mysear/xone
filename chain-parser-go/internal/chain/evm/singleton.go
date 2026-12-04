package evm

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"math/big"
	"strings"

	"golang.org/x/crypto/sha3"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

// Storage/getter layouts are pinned to Uniswap/v4-core
// bea7f6d1c11cd5dc4f0d5151ffa37a1c239feee6 (StateLibrary.sol, Pool.sol), and
// pancakeswap/infinity-core 3c5ef1be1f71442d8bc60cc6fd11f9c677b714df
// (CLPoolManager.sol, Tick.sol). StateLibrary functions are internal: V4 reads
// use the manager's actual extsload(bytes32) entrypoint, never a library ABI.
func singletonKeccak(data []byte) []byte {
	h := sha3.NewLegacyKeccak256()
	_, _ = h.Write(data)
	return h.Sum(nil)
}
func singletonSelector(signature string) string {
	return "0x" + hex.EncodeToString(singletonKeccak([]byte(signature))[:4])
}
func singletonHex(s string, size int) bool {
	if len(s) != 2+size*2 || !strings.HasPrefix(s, "0x") || s != strings.ToLower(s) {
		return false
	}
	_, err := hex.DecodeString(s[2:])
	return err == nil
}
func singletonSlotOffset(slot []byte, offset int64) []byte {
	n := new(big.Int).Add(new(big.Int).SetBytes(slot), big.NewInt(offset))
	n.Mod(n, new(big.Int).Lsh(big.NewInt(1), 256))
	return n.FillBytes(make([]byte, 32))
}
func singletonMappingSlot(key, slot []byte) []byte {
	encoded := make([]byte, 0, 64)
	encoded = append(encoded, key...)
	encoded = append(encoded, slot...)
	return singletonKeccak(encoded)
}

type singletonHookImmutable struct {
	address  string
	offsets  []int
	mismatch string
}

func (a *Adapter) verifySingletonHookRuntime(ctx context.Context, anchor map[string]any, hook string, size int, expected string, immutables ...singletonHookImmutable) error {
	var code string
	if err := a.Client.Call(ctx, "eth_getCode", []any{hook, anchor}, &code); err != nil {
		return fmt.Errorf("SINGLETON_HOOK_CODE: %w", err)
	}
	if !singletonHex(code, size) {
		return errors.New("SINGLETON_HOOK_CODE_IDENTITY")
	}
	runtime, _ := hex.DecodeString(code[2:])
	for _, immutable := range immutables {
		address, _ := hex.DecodeString(immutable.address[2:])
		var expectedWord [32]byte
		copy(expectedWord[12:], address)
		for _, offset := range immutable.offsets {
			word := runtime[offset : offset+32]
			if !bytes.Equal(word, expectedWord[:]) {
				return errors.New(immutable.mismatch)
			}
			clear(word)
		}
	}
	digest := sha256.Sum256(runtime)
	if hex.EncodeToString(digest[:]) != expected {
		return errors.New("SINGLETON_HOOK_CODE_IDENTITY")
	}
	return nil
}

// Runtime templates and immutable offsets come from v4-manager-settlement-build.cjs.
func (a *Adapter) verifyV4SettlementHook(ctx context.Context, anchor map[string]any, hook, manager string) error {
	return a.verifySingletonHookRuntime(ctx, anchor, hook, 901, "713061d76fed7f5ec294ea9d743f8b803b8f085e0d13deaa2a99f28262aaca3f",
		singletonHookImmutable{manager, []int{146, 459}, "SINGLETON_HOOK_MANAGER_MISMATCH"})
}

func (a *Adapter) verifyInfinitySettlementHook(ctx context.Context, anchor map[string]any, hook, manager string) error {
	raw, err := a.stableCall(ctx, manager, singletonSelector("vault()"), anchor, 1)
	if err != nil {
		return fmt.Errorf("SINGLETON_HOOK_VAULT: %w", err)
	}
	address, err := wordUint(raw, 160)
	if err != nil || address.Sign() == 0 {
		return errors.New("SINGLETON_HOOK_VAULT_INVALID")
	}
	vault := fmt.Sprintf("0x%040x", address)
	var code string
	if err := a.Client.Call(ctx, "eth_getCode", []any{vault, anchor}, &code); err != nil {
		return fmt.Errorf("SINGLETON_HOOK_VAULT: %w", err)
	}
	if !strings.HasPrefix(code, "0x") || len(code) > 2+2*24576 {
		return errors.New("SINGLETON_HOOK_VAULT_CODE")
	}
	runtime, err := hex.DecodeString(code[2:])
	if err != nil {
		return errors.New("SINGLETON_HOOK_VAULT_CODE")
	}
	digest := sha256.Sum256(runtime)
	switch hex.EncodeToString(digest[:]) {
	case "3accc3af412dcad7df29e86a12bb9e0426356695f5eddb189c0c55b272abb6a0", infinityBinVaultSHA256:
	default:
		return errors.New("SINGLETON_HOOK_VAULT_CODE")
	}
	if err := a.verifyInfinityHookCode(ctx, anchor, hook, manager, vault); err != nil {
		return err
	}
	data := singletonSelector("isAppRegistered(address)") + strings.Repeat("0", 24) + manager[2:]
	raw, err = a.stableCall(ctx, vault, data, anchor, 1)
	if err != nil {
		return fmt.Errorf("SINGLETON_HOOK_VAULT: %w", err)
	}
	registered, err := wordUint(raw, 1)
	if err != nil || registered.Sign() == 0 {
		return errors.New("SINGLETON_HOOK_VAULT_UNREGISTERED")
	}
	return nil
}

func (a *Adapter) verifyInfinityHookCode(ctx context.Context, anchor map[string]any, hook, manager, vault string) error {
	return a.verifySingletonHookRuntime(ctx, anchor, hook, 1354, "b19fdab8fb2b4ef318403ac9001afeaa4c89ebe1efbd1ede4e20a6e7b73482d8",
		singletonHookImmutable{manager, []int{844, 1121}, "SINGLETON_HOOK_MANAGER_MISMATCH"},
		singletonHookImmutable{vault, []int{929, 1169}, "SINGLETON_HOOK_VAULT_MISMATCH"})
}

func (a *Adapter) readSingletonCL(ctx context.Context, p config.PoolConfig, anchor map[string]any) (domain.Pool, error) {
	return a.readSingletonCLSnapshot(ctx, p, anchor, nil)
}

// SingletonAdvancedReadConfig is an explicit opt-in, independent of legacy config admission.
type SingletonAdvancedReadConfig struct {
	State               domain.SingletonAdvancedState
	TickWordRadius      uint32
	MaxInitializedTicks uint32
	MaxSteps            uint32
}

func (a *Adapter) ReadSingletonAdvanced(ctx context.Context, request SingletonAdvancedReadConfig) (domain.SingletonAdvancedState, error) {
	state := request.State
	if err := state.ValidateIdentity(); err != nil {
		return domain.SingletonAdvancedState{}, err
	}
	s := state.Snapshot
	p := config.PoolConfig{ID: s.Manager + "/" + s.PoolID, Protocol: state.Protocol, Token0: state.Currency0, Token1: state.Currency1,
		FeeNumerator: uint64(state.KeyFee), FeeDenominator: 1000000,
		SingletonCL: &config.SingletonCLPoolConfig{Manager: s.Manager, ExpectedManagerCodeSHA256: s.ManagerCodeSHA256,
			PoolID: s.PoolID, LPFee: state.KeyFee, TickSpacing: s.Core.TickSpacing, Parameters: s.Parameters,
			TickWordRadius: request.TickWordRadius, MaxInitializedTicks: request.MaxInitializedTicks, MaxSteps: request.MaxSteps}}
	anchor := map[string]any{"blockHash": state.SnapshotBlockHash, "requireCanonical": true}
	pool, err := a.readSingletonCLSnapshot(ctx, p, anchor, &state)
	if err != nil {
		return domain.SingletonAdvancedState{}, err
	}
	state.Snapshot = *pool.SingletonCL
	if err := state.Validate(); err != nil {
		return domain.SingletonAdvancedState{}, err
	}
	return state, nil
}
func (a *Adapter) readSingletonCLSnapshot(ctx context.Context, p config.PoolConfig, anchor map[string]any, advanced *domain.SingletonAdvancedState) (domain.Pool, error) {
	fail := func(code string) (domain.Pool, error) { return domain.Pool{}, errors.New(code) }
	profile, known := domain.Protocol(p.Protocol)
	if !known || profile.Family != "singleton" || (p.Protocol != "uniswap-v4" && p.Protocol != "pancake-infinity-cl") {
		return fail("SINGLETON_PROTOCOL_UNSUPPORTED")
	}
	v := p.SingletonCL
	if v == nil || v.TickWordRadius > 16 || v.MaxInitializedTicks == 0 || v.MaxInitializedTicks > 4096 || v.MaxSteps == 0 || v.MaxSteps > 8192 {
		return fail("SINGLETON_CONFIG_REQUIRED")
	}
	if domain.ValidateEVMIdentity(v.Manager, v.ExpectedManagerCodeSHA256) != nil || v.Manager == domain.SingletonZeroAddress {
		return fail("SINGLETON_MANAGER_IDENTITY")
	}
	var rawID string
	var err error
	hooks := domain.SingletonZeroAddress
	if advanced == nil {
		rawID, err = domain.SingletonPoolID(p.Protocol, v.Manager, p.Token0, p.Token1, v.LPFee, v.TickSpacing, v.Parameters)
	} else {
		rawID, err = advanced.KeyID()
		hooks = advanced.Snapshot.Hooks
	}
	if err != nil {
		return domain.Pool{}, fmt.Errorf("SINGLETON_KEY: %w", err)
	}
	if rawID != v.PoolID || p.ID != v.Manager+"/"+rawID {
		return fail("SINGLETON_POOL_IDENTITY")
	}
	if p.FeeNumerator != uint64(v.LPFee) || p.FeeDenominator != 1000000 {
		return fail("SINGLETON_FEE_CONFIG")
	}
	blockHash, ok := anchor["blockHash"].(string)
	if !ok || len(anchor) != 2 || !singletonHex(blockHash, 32) || anchor["requireCanonical"] != true {
		return fail("SINGLETON_BLOCK_HASH_REQUIRED")
	}

	var code string
	if err = a.Client.Call(ctx, "eth_getCode", []any{v.Manager, anchor}, &code); err != nil {
		return domain.Pool{}, fmt.Errorf("SINGLETON_MANAGER_CODE: %w", err)
	}
	if !strings.HasPrefix(code, "0x") {
		return fail("SINGLETON_CODE_ENCODING")
	}
	runtime, err := hex.DecodeString(code[2:])
	if err != nil || len(runtime) == 0 {
		return fail("SINGLETON_CODE_ENCODING")
	}
	digest := sha256.Sum256(runtime)
	if hex.EncodeToString(digest[:]) != v.ExpectedManagerCodeSHA256 {
		return fail("SINGLETON_CODE_HASH_MISMATCH")
	}
	if isStandardClone(runtime) {
		return fail("SINGLETON_MANAGER_PROXY_UNSUPPORTED")
	}
	if advanced != nil && advanced.HookModel == domain.V4SettlementHookModel {
		if err := a.verifyV4SettlementHook(ctx, anchor, hooks, v.Manager); err != nil {
			return domain.Pool{}, err
		}
	}
	if advanced != nil && advanced.HookModel == domain.InfinitySettlementHookModel {
		if err := a.verifyInfinitySettlementHook(ctx, anchor, hooks, v.Manager); err != nil {
			return domain.Pool{}, err
		}
	}

	callValidated := func(data string, words int, validate func([]byte) error) ([]byte, error) {
		var result string
		var decoded []byte
		_, err := rpc.CallValidated(ctx, a.Client, "eth_call", []any{map[string]string{"to": v.Manager, "data": data}, anchor}, &result, func(candidate *string) error {
			if !strings.HasPrefix(*candidate, "0x") {
				return errors.New("SINGLETON_ABI_ENCODING")
			}
			raw, err := hex.DecodeString((*candidate)[2:])
			if err != nil || len(raw) != words*32 {
				return errors.New("SINGLETON_ABI_SIZE")
			}
			if validate != nil {
				if err = validate(raw); err != nil {
					return err
				}
			}
			decoded = raw
			return nil
		})
		if err != nil {
			return nil, fmt.Errorf("SINGLETON_RPC_CALL: %w", err)
		}
		return decoded, nil
	}
	call := func(data string, words int) ([]byte, error) {
		return callValidated(data, words, nil)
	}
	rawBytes, _ := hex.DecodeString(rawID[2:])
	base := singletonMappingSlot(rawBytes, singletonSlotOffset(make([]byte, 32), 6))
	extsload := func(slot []byte) ([]byte, error) {
		return call(singletonSelector("extsload(bytes32)")+hex.EncodeToString(slot), 1)
	}
	var price, tick, protocolFee, lpFee *big.Int
	var fee0, fee1 uint32
	var liquidityRaw []byte
	validateSlot := func() error {
		if tick.Int64() < int64(domain.MinV3Tick) || tick.Int64() >= int64(domain.MaxV3Tick) {
			return errors.New("SINGLETON_TICK_RANGE")
		}
		if (advanced == nil && (lpFee.Uint64() != uint64(v.LPFee) || lpFee.Uint64() >= 1000000)) ||
			(advanced != nil && (lpFee.Uint64() > 1000000 || v.LPFee != domain.SingletonDynamicFeeFlag && lpFee.Uint64() != uint64(v.LPFee))) {
			return errors.New("SINGLETON_LP_FEE_MISMATCH")
		}
		fee0, fee1 = uint32(protocolFee.Uint64())&0xfff, uint32(protocolFee.Uint64())>>12
		maxProtocolFee := uint32(1000)
		if p.Protocol == "pancake-infinity-cl" {
			maxProtocolFee = 4000
		}
		if fee0 > maxProtocolFee || fee1 > maxProtocolFee {
			return errors.New("SINGLETON_PROTOCOL_FEE_RANGE")
		}
		if domain.ValidateV3PriceTick(price, int32(tick.Int64())) != nil {
			return errors.New("SINGLETON_PRICE_TICK_MISMATCH")
		}
		return nil
	}
	if p.Protocol == "uniswap-v4" {
		_, e := callValidated(singletonSelector("extsload(bytes32)")+hex.EncodeToString(base), 1, func(slot []byte) error {
			// The high 24 reserved bits of Slot0 must remain zero for this version.
			if slot[0] != 0 || slot[1] != 0 || slot[2] != 0 {
				return errors.New("SINGLETON_SLOT0_RESERVED")
			}
			price = new(big.Int).SetBytes(slot[12:])
			tick = new(big.Int).SetBytes(slot[9:12])
			if slot[9]&128 != 0 {
				tick.Sub(tick, big.NewInt(1<<24))
			}
			protocolFee = new(big.Int).SetBytes(slot[6:9])
			lpFee = new(big.Int).SetBytes(slot[3:6])
			return validateSlot()
		})
		if e != nil {
			return domain.Pool{}, e
		}
		liquidityRaw, err = extsload(singletonSlotOffset(base, 3))
	} else {
		_, e := callValidated(singletonSelector("paused()"), 1, func(paused []byte) error {
			flag, err := wordUint(paused, 1)
			if err != nil || flag.Sign() != 0 {
				return errors.New("SINGLETON_MANAGER_PAUSED")
			}
			return nil
		})
		if e != nil {
			return domain.Pool{}, e
		}
		_, e = callValidated(singletonSelector("poolIdToPoolKey(bytes32)")+rawID[2:], 6, func(key []byte) error {
			// Getter order: currency0, currency1, hooks, poolManager, fee, parameters.
			for i, expected := range []string{p.Token0, p.Token1, hooks, v.Manager} {
				word := key[i*32 : (i+1)*32]
				if new(big.Int).SetBytes(word[:12]).Sign() != 0 || "0x"+hex.EncodeToString(word[12:]) != expected {
					return errors.New("SINGLETON_RETURNED_KEY_IDENTITY")
				}
			}
			fee, err := wordUint(key[128:160], 24)
			if err != nil || fee.Uint64() != uint64(v.LPFee) || "0x"+hex.EncodeToString(key[160:192]) != v.Parameters {
				return errors.New("SINGLETON_RETURNED_KEY_PARAMETERS")
			}
			return nil
		})
		if e != nil {
			return domain.Pool{}, e
		}
		if advanced != nil && hooks != domain.SingletonZeroAddress {
			var result string
			params, _ := hex.DecodeString(v.Parameters[2:])
			_, err := rpc.CallValidated(ctx, a.Client, "eth_call", []any{map[string]string{"to": hooks, "data": singletonSelector("getHooksRegistrationBitmap()")}, anchor}, &result, func(candidate *string) error {
				if !singletonHex(*candidate, 32) {
					return errors.New("SINGLETON_HOOK_BITMAP")
				}
				b, _ := hex.DecodeString((*candidate)[2:])
				bitmap, err := wordUint(b, 16)
				if err != nil || bitmap.Uint64() != new(big.Int).SetBytes(params[30:]).Uint64() {
					return errors.New("SINGLETON_HOOK_BITMAP")
				}
				return nil
			})
			if err != nil {
				return domain.Pool{}, fmt.Errorf("SINGLETON_HOOK_BITMAP: %w", err)
			}
		}
		_, e = callValidated(singletonSelector("getSlot0(bytes32)")+rawID[2:], 4, func(slot []byte) error {
			var err error
			price, err = wordUint(slot[:32], 160)
			if err != nil {
				return errors.New("SINGLETON_PRICE_WIDTH")
			}
			tick, err = wordInt(slot[32:64], 24)
			if err != nil {
				return errors.New("SINGLETON_TICK_WIDTH")
			}
			protocolFee, err = wordUint(slot[64:96], 24)
			if err != nil {
				return errors.New("SINGLETON_PROTOCOL_FEE_WIDTH")
			}
			lpFee, err = wordUint(slot[96:128], 24)
			if err != nil {
				return errors.New("SINGLETON_LP_FEE_WIDTH")
			}
			return validateSlot()
		})
		if e != nil {
			return domain.Pool{}, e
		}
		liquidityRaw, err = call(singletonSelector("getLiquidity(bytes32)")+rawID[2:], 1)
	}
	if err != nil {
		return domain.Pool{}, err
	}
	liquidity, err := wordUint(liquidityRaw, 128)
	if err != nil {
		return fail("SINGLETON_LIQUIDITY_WIDTH")
	}
	core := domain.ConcentratedState{SqrtPriceX96: domain.Amount(price.String()), Tick: int32(tick.Int64()), Liquidity: domain.Amount(liquidity.String()), TickSpacing: v.TickSpacing, MaxSteps: v.MaxSteps, TickWords: []domain.V3BitmapWord{}, Ticks: []domain.V3Tick{}}
	center := floorDiv(floorDiv(core.Tick, v.TickSpacing), 256)
	lower, upper := center-int32(v.TickWordRadius), center+int32(v.TickWordRadius)
	minWord := floorDiv(floorDiv(domain.MinV3Tick, v.TickSpacing), 256)
	maxWord := floorDiv(floorDiv(domain.MaxV3Tick, v.TickSpacing), 256)
	if lower < minWord {
		lower = minWord
	}
	if upper > maxWord {
		upper = maxWord
	}
	initialized := []int32{}
	for pos := lower; pos <= upper; pos++ {
		data := singletonSelector("getPoolBitmapInfo(bytes32,int16)") + rawID[2:] + signedArg(pos)
		if p.Protocol == "uniswap-v4" {
			key, _ := hex.DecodeString(signedArg(pos))
			slot := singletonMappingSlot(key, singletonSlotOffset(base, 5))
			data = singletonSelector("extsload(bytes32)") + hex.EncodeToString(slot)
		}
		var ticks []int32
		b, err := callValidated(data, 1, func(word []byte) error {
			var err error
			ticks, err = domain.V3BitmapTicks(pos, v.TickSpacing, new(big.Int).SetBytes(word))
			if err != nil {
				return errors.New("SINGLETON_BITMAP_TICK_RANGE")
			}
			return nil
		})
		if err != nil {
			return domain.Pool{}, err
		}
		if len(initialized)+len(ticks) > int(v.MaxInitializedTicks) {
			return fail("SINGLETON_INITIALIZED_TICK_BUDGET")
		}
		bitmap := new(big.Int).SetBytes(b)
		core.TickWords = append(core.TickWords, domain.V3BitmapWord{WordPos: pos, Bitmap: domain.Amount(bitmap.String())})
		initialized = append(initialized, ticks...)
	}

	// Both pinned cores floor MIN_TICK/tickSpacing (unlike V3's truncation).
	numTicks := domain.MaxV3Tick/v.TickSpacing - floorDiv(domain.MinV3Tick, v.TickSpacing) + 1
	maxGross := new(big.Int).Quo(new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 128), big.NewInt(1)), big.NewInt(int64(numTicks)))
	for _, index := range initialized {
		isV4 := p.Protocol == "uniswap-v4"
		data := singletonSelector("getPoolTickInfo(bytes32,int24)") + rawID[2:] + signedArg(index)
		words := 4
		if isV4 {
			key, _ := hex.DecodeString(signedArg(index))
			slot := singletonMappingSlot(key, singletonSlotOffset(base, 4))
			data = singletonSelector("extsload(bytes32)") + hex.EncodeToString(slot)
			words = 1
		}
		var gross, net *big.Int
		_, err := callValidated(data, words, func(b []byte) error {
			if isV4 {
				gross = new(big.Int).SetBytes(b[16:])
				net = new(big.Int).SetBytes(b[:16])
				if b[0]&128 != 0 {
					net.Sub(net, new(big.Int).Lsh(big.NewInt(1), 128))
				}
			} else {
				var err error
				gross, err = wordUint(b[:32], 128)
				if err != nil {
					return errors.New("SINGLETON_TICK_GROSS_WIDTH")
				}
				net, err = wordInt(b[32:64], 128)
				if err != nil {
					return errors.New("SINGLETON_TICK_NET_WIDTH")
				}
				// Fee-growth words are uint256.
			}
			if gross.Sign() == 0 || gross.Cmp(maxGross) > 0 {
				return errors.New("SINGLETON_TICK_GROSS")
			}
			if new(big.Int).Abs(net).Cmp(gross) > 0 {
				return errors.New("SINGLETON_TICK_NET")
			}
			return nil
		})
		if err != nil {
			return domain.Pool{}, err
		}
		core.Ticks = append(core.Ticks, domain.V3Tick{Tick: index, LiquidityGross: domain.Amount(gross.String()), LiquidityNet: net.String()})
	}

	state := &domain.SingletonCLState{Manager: v.Manager, ManagerCodeSHA256: v.ExpectedManagerCodeSHA256, PoolID: rawID, Hooks: hooks, Parameters: v.Parameters, LPFee: uint32(lpFee.Uint64()), ProtocolFee0: fee0, ProtocolFee1: fee1, Core: core}
	pool := domain.Pool{ChainKey: a.Chain.Key, PoolID: p.ID, Protocol: p.Protocol, Token0: p.Token0, Token1: p.Token1, Reserve0: "0", Reserve1: "0", FeeNumerator: uint64(v.LPFee), FeeDenominator: 1000000, AdapterVersion: profile.AdapterVersion, TokenBehavior: "standard", SingletonCL: state}
	if advanced == nil {
		if err := pool.Validate(); err != nil {
			return domain.Pool{}, fmt.Errorf("SINGLETON_STATE: %w", err)
		}
	}
	return pool, nil
}
