package evm

import (
	"context"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"math/big"
	"math/rand"
	"os"
	"slices"
	"strings"
	"testing"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

type rssBinCode struct {
	manager, vault []byte
}

// The production reader pins the exact compiler outputs by SHA-256. Extract
// only these two bytecodes, never fixture storage, calls, keys or balances.
func rssBinTemplates(t *testing.T) rssBinCode {
	t.Helper()
	raw, err := os.ReadFile("../../../test/contracts/infinity-bin-service.json")
	if err != nil {
		t.Fatal(err)
	}
	var d struct {
		Manager, Vault string
		RPCbanks       []struct{ Code map[string]string }
	}
	if err := json.Unmarshal(raw, &d); err != nil || len(d.RPCbanks) == 0 {
		t.Fatalf("loading Bin bytecode: %v", err)
	}
	code := func(address string) []byte {
		b, err := hex.DecodeString(strings.TrimPrefix(d.RPCbanks[0].Code[address], "0x"))
		if err != nil || len(b) == 0 {
			t.Fatalf("missing or invalid runtime for %s: %v", address, err)
		}
		return b
	}
	return rssBinCode{manager: code(d.Manager), vault: code(d.Vault)}
}

type rssBinCase struct {
	rpc                                                         *rssRPC
	cfg                                                         config.PoolConfig
	block                                                       domain.BlockRef
	want                                                        domain.Pool
	code, paused, key, slot, getter, child, bin, reserves, next rssKey
}

func (c *rssBinCase) read() (domain.Pool, error) {
	return c.rpc.adapter().readInfinityBin(context.Background(), c.cfg, rssAnchor(), c.block)
}

func rssNewBin(t *testing.T, templates rssBinCode, seed int64, count int) *rssBinCase {
	rng := rand.New(rand.NewSource(seed))
	random := func(size int) []byte {
		b := make([]byte, size)
		rng.Read(b)
		return b
	}
	number := func(size int) *big.Int { return new(big.Int).SetBytes(random(size)) }
	manager := "0x" + hex.EncodeToString(random(20))
	vaultBytes := random(20)
	vault := "0x" + hex.EncodeToString(vaultBytes)
	// solc 0.8.26 immutableReferences for BinPoolManager (3c5ef1be).
	runtime := slices.Clone(templates.manager)
	for _, start := range []int{1921, 2767, 3756, 6803, 7198} {
		copy(runtime[start+12:start+32], vaultBytes)
	}
	tokens := []string{"0x01" + hex.EncodeToString(random(19)), "0x02" + hex.EncodeToString(random(19))}
	tokenCodes := [][]byte{random(64), random(64)}
	fee := uint32(rng.Intn(100001))
	step := uint32(1 + rng.Intn(100))
	params := rssInt(int64(step) * 65536)
	key := rssAddr(tokens[0]) + rssAddr(tokens[1]) + rssInt(0) + rssAddr(manager) + rssInt(int64(fee)) + params
	id := rssHash(key)
	v := &config.InfinityBinConfig{
		Manager: manager, ExpectedManagerCodeSHA256: rssSHA(runtime),
		Vault: vault, ExpectedVaultCodeSHA256: rssSHA(templates.vault),
		PoolID: "0x" + id, LPFee: fee, BinStep: step, TokenPolicy: "standard",
		ExpectedToken0CodeSHA256: rssSHA(tokenCodes[0]), ExpectedToken1CodeSHA256: rssSHA(tokenCodes[1]),
		MaxBins: 16, MaxTreeWords: 32, MaxSteps: 128,
	}
	p := config.PoolConfig{Protocol: "pancake-infinity-bin", ID: manager + "/" + v.PoolID,
		Token0: tokens[0], Token1: tokens[1], FeeNumerator: uint64(fee), FeeDenominator: 1000000, InfinityBin: v}
	block := domain.BlockRef{ChainKey: rssChain, Number: uint64(rng.Uint32()), Hash: rssBlockHash, TimestampMS: (1700000000 + uint64(rng.Intn(1000000))) * 1000}
	s := &domain.InfinityBinState{
		Manager: manager, ManagerCodeSHA256: v.ExpectedManagerCodeSHA256, Vault: vault, VaultCodeSHA256: v.ExpectedVaultCodeSHA256,
		PoolID: v.PoolID, Hooks: "0x" + strings.Repeat("0", 40), Parameters: "0x" + params,
		Token0CodeSHA256: v.ExpectedToken0CodeSHA256, Token1CodeSHA256: v.ExpectedToken1CodeSHA256,
		BinStep: step, LPFee: fee, ProtocolFee0: uint32(rng.Intn(4001)), ProtocolFee1: uint32(rng.Intn(4001)),
		MaxBins: v.MaxBins, MaxTreeWords: v.MaxTreeWords, MaxSteps: v.MaxSteps,
		BlockNumber: block.Number, Timestamp: block.TimestampMS / 1000, BlockHash: block.Hash,
	}
	r := rssNewRPC(t)
	c := &rssBinCase{rpc: r, cfg: p, block: block, want: domain.Pool{
		ChainKey: rssChain, PoolID: p.ID, Protocol: p.Protocol, Token0: p.Token0, Token1: p.Token1,
		FeeNumerator: uint64(fee), FeeDenominator: 1000000, Reserve0: "0", Reserve1: "0", TokenBehavior: "standard",
		AdapterVersion: "pancake-infinity-bin/3c5ef1be-static-1", InfinityBin: s,
	}}
	c.code = r.code(manager, runtime)
	r.code(vault, templates.vault)
	r.call(manager, "vault()", "", rssAddr(vault))
	c.paused = r.call(manager, "paused()", "", rssInt(0))
	r.call(vault, "isAppRegistered(address)", rssAddr(manager), rssInt(1))
	c.key = r.call(manager, "poolIdToPoolKey(bytes32)", id, key)
	for i, token := range tokens {
		r.code(token, tokenCodes[i])
		r.call(token, "decimals()", "", rssInt(int64(rng.Intn(19))))
		reserve, accrued := number(32), number(24)
		r.call(vault, "reservesOfApp(address,address)", rssAddr(manager)+rssAddr(token), rssWord(reserve))
		r.call(manager, "protocolFeesAccrued(address)", rssAddr(token), rssWord(accrued))
		if i == 0 {
			s.AppReserve0, s.ProtocolFees0 = domain.Amount(reserve.String()), domain.Amount(accrued.String())
		} else {
			s.AppReserve1, s.ProtocolFees1 = domain.Amount(reserve.String()), domain.Amount(accrued.String())
		}
	}

	base := rssHash(id + rssInt(5))
	ext := func(slot, value string) rssKey { return r.call(manager, "extsload(bytes32)", slot, value) }
	mapping := func(offset int64, index uint32) string {
		return rssHash(rssInt(int64(index)) + rssOffset(base, offset))
	}
	s.ActiveID = 1<<23 + uint32(rng.Intn(8192))
	if seed%2 == 0 {
		s.ActiveID = 1<<24 - s.ActiveID - 1
	}
	protocol := int64(s.ProtocolFee1)*4096 + int64(s.ProtocolFee0)
	c.slot = ext(base, fmt.Sprintf("%046x%06x%03x%03x%06x", 0, fee, s.ProtocolFee1, s.ProtocolFee0, s.ActiveID))
	c.getter = r.call(manager, "getSlot0(bytes32)", id, rssInt(int64(s.ActiveID))+rssInt(protocol)+rssInt(int64(fee)))

	// Mix shared leaves and sparse branches across the full 24-bit space.
	// A burned active bin may still carry dust despite having no bitmap bit.
	detached := count > 1 && seed%5 == 0
	ids := []uint32{s.ActiveID}
	if detached {
		ids = nil
	}
	for len(ids) < count {
		bid := 1 + uint32(rng.Intn(0xfffffe))
		switch len(ids) {
		case 1:
			bid = s.ActiveID ^ uint32(1+rng.Intn(255))
		case 2:
			bid = s.ActiveID ^ uint32(256+rng.Intn(65280))
		}
		if bid != s.ActiveID && !slices.Contains(ids, bid) {
			ids = append(ids, bid)
		}
	}
	slices.Sort(ids)
	root := new(big.Int)
	l1, l2 := map[uint32]*big.Int{}, map[uint32]*big.Int{}
	for _, bid := range ids {
		hi, mid := bid/65536, bid/256
		root.SetBit(root, int(hi), 1)
		if l1[hi] == nil {
			l1[hi] = new(big.Int)
		}
		if l2[mid] == nil {
			l2[mid] = new(big.Int)
		}
		l1[hi].SetBit(l1[hi], int(mid%256), 1)
		l2[mid].SetBit(l2[mid], int(bid%256), 1)
	}
	s.TreeLevel0 = domain.Amount(root.String())
	ext(rssOffset(base, 4), rssWord(root))
	for _, bid := range ids {
		hi, mid := bid/65536, bid/256
		if bits := l1[hi]; bits != nil {
			c.child = ext(mapping(5, hi), rssWord(bits))
			s.TreeLevel1 = append(s.TreeLevel1, domain.InfinityBinTreeWord{Index: hi, Value: domain.Amount(bits.String())})
			delete(l1, hi)
		}
		if bits := l2[mid]; bits != nil {
			ext(mapping(6, mid), rssWord(bits))
			s.TreeLevel2 = append(s.TreeLevel2, domain.InfinityBinTreeWord{Index: mid, Value: domain.Amount(bits.String())})
			delete(l2, mid)
		}
	}
	encodeBin := func(bid uint32, dust bool) domain.InfinityBinEntry {
		r0, r1, shares := number(16), number(16), number(32)
		if dust {
			r0, r1, shares = number(1), number(1), big.NewInt(1000)
		}
		arg := rssInt(int64(bid))
		// The third getter word (liquidity) is not part of domain.Pool.
		c.bin = r.call(manager, "getBin(bytes32,uint24)", id+arg, rssWord(r0)+rssWord(r1)+rssWord(number(32))+rssWord(shares))
		c.reserves = ext(mapping(1, bid), fmt.Sprintf("%032x%032x", r1, r0))
		ext(mapping(2, bid), rssWord(shares))
		prev, next := uint32(0xffffff), uint32(0)
		for _, other := range ids {
			if other < bid {
				prev = other
			}
			if other > bid {
				next = other
				break
			}
		}
		const neighbor = "getNextNonEmptyBin(bytes32,bool,uint24)"
		r.call(manager, neighbor, id+rssInt(1)+arg, rssInt(int64(prev)))
		c.next = r.call(manager, neighbor, id+rssInt(0)+arg, rssInt(int64(next)))
		return domain.InfinityBinEntry{ID: bid, Reserve0: domain.Amount(r0.String()), Reserve1: domain.Amount(r1.String()), TotalShares: domain.Amount(shares.String())}
	}
	for _, bid := range ids {
		s.Bins = append(s.Bins, encodeBin(bid, false))
	}
	if detached {
		dust := encodeBin(s.ActiveID, true)
		s.DetachedActive = &dust
	}
	return c
}

func TestRandomStateInfinityBin(t *testing.T) {
	templates := rssBinTemplates(t)
	for i := 0; i < 200; i++ {
		seed := int64(0xb17000 + i)
		t.Run(fmt.Sprintf("seed_%d", seed), func(t *testing.T) {
			c := rssNewBin(t, templates, seed, 4+int(seed%5))
			got, err := c.read()
			if err != nil {
				t.Fatal(err)
			}
			c.rpc.checkConsumed()
			rssCheckPool(t, got, c.want)
		})
	}
}

func TestRandomStateInfinityBinInvalid(t *testing.T) {
	templates := rssBinTemplates(t)
	for i := 0; i < 7; i++ {
		seed := int64(0xbad000 + i)
		for _, tc := range []struct {
			name, want string
			corrupt    func(*rssBinCase)
		}{
			{"short", "STABLE_ABI_SIZE", func(c *rssBinCase) { c.rpc.results[c.getter] = c.rpc.results[c.getter][:2+95*2] }},
			{"long", "STABLE_ABI_SIZE", func(c *rssBinCase) { c.rpc.results[c.slot] += rssInt(0) }},
			{"hash", "STABLE_CODE_HASH_MISMATCH", func(c *rssBinCase) { c.rpc.results[c.code] = "0x6000" }},
			{"paused", "INFINITY_BIN_MANAGER_PAUSED", func(c *rssBinCase) { c.rpc.results[c.paused] = "0x" + rssInt(1) }},
			{"step", "INFINITY_BIN_KEY_PARAMETERS", func(c *rssBinCase) { c.rpc.results[c.key] = c.rpc.results[c.key][:2+5*64] + rssInt(0) }},
			{"reserved", "INFINITY_BIN_SLOT0_UNUSED", func(c *rssBinCase) { c.rpc.results[c.slot] = "0x1" + c.rpc.results[c.slot][3:] }},
			{"emptyChild", "INFINITY_BIN_TREE_EMPTY_CHILD", func(c *rssBinCase) { c.rpc.results[c.child] = "0x" + rssInt(0) }},
			{"width", "V3_ABI_UNSIGNED_WIDTH", func(c *rssBinCase) { c.rpc.results[c.bin] = "0x1" + c.rpc.results[c.bin][3:] }},
			{"reserves", "INFINITY_BIN_BIN_STORAGE_MISMATCH", func(c *rssBinCase) { c.rpc.results[c.reserves] = "0x" + rssInt(0) }},
			{"neighbor", "INFINITY_BIN_TREE_GETTER_MISMATCH", func(c *rssBinCase) { c.rpc.results[c.next] = "0x" + rssInt(0xffffff) }},
			{"block", "INFINITY_BIN_FIXED_BLOCK_BINDING", func(c *rssBinCase) { c.block.Hash = "0x" + strings.Repeat("0", 64) }},
		} {
			t.Run(fmt.Sprintf("%s/seed_%d", tc.name, seed), func(t *testing.T) {
				c := rssNewBin(t, templates, seed, 4)
				tc.corrupt(c)
				_, err := c.read()
				rssCheckError(t, err, tc.want)
			})
		}
	}
}

func TestRandomStateInfinityBinMissingPrefix(t *testing.T) {
	templates := rssBinTemplates(t)
	for _, method := range []string{"eth_call", "eth_getCode"} {
		t.Run(method, func(t *testing.T) {
			c := rssNewBin(t, templates, 1, 1)
			key := c.paused
			if method == "eth_getCode" {
				key = c.code
			}
			c.rpc.results[key] = strings.TrimPrefix(c.rpc.results[key], "0x")
			got, err := c.read()
			if _, unused := c.rpc.results[key]; unused {
				t.Fatalf("read stopped before malformed %s: %v", method, err)
			}
			if err == nil {
				c.rpc.checkConsumed()
				rssCheckPool(t, got, c.want)
				t.Skipf("readInfinityBin accepts %s DATA without the required 0x prefix", method)
			}
		})
	}
}
