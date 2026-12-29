package domain

// Independent protobuf wire encoders for Balancer-family and Trident state.
// Tags and scalar kinds are copied from state.proto lines 51-57, 326-374,
// 417-422, 344-350 and 836-857.  No expected byte string is obtained by
// calling a production ToProto function.

import (
	"bytes"
	"encoding/hex"
	"encoding/json"
	"math/big"
	"os"
	"reflect"
	"strconv"
	"strings"
	"testing"

	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/reflect/protoreflect"
	pb "xone/common/protoc/golang/dexpb"
)

type bwRNG struct {
	x        uint64
	seen     map[string]struct{}
	seenAddr map[string]struct{}
	seenU64  map[uint64]struct{}
}

func (r *bwRNG) next() uint64 {
	r.x += 0x9e3779b97f4a7c15
	z := r.x
	z = (z ^ (z >> 30)) * 0xbf58476d1ce4e5b9
	z = (z ^ (z >> 27)) * 0x94d049bb133111eb
	return z ^ (z >> 31)
}
func (r *bwRNG) amount(i int) Amount {
	if r.seen == nil {
		r.seen = map[string]struct{}{}
	}
	for {
		var n *big.Int
		mode := r.next() % 10
		if mode == 0 {
			n = new(big.Int)
		} else if mode == 1 {
			n = new(big.Int).Sub(new(big.Int).Lsh(big.NewInt(1), 256), big.NewInt(1))
		} else {
			w := int(r.next() % 33)
			b := make([]byte, w)
			for j := range b {
				b[j] = byte(r.next() >> ((j % 8) * 8))
			}
			n = new(big.Int).SetBytes(b)
		}
		v := n.String()
		if _, ok := r.seen[v]; !ok {
			r.seen[v] = struct{}{}
			return Amount(v)
		}
		i = 2
	}
}
func (r *bwRNG) u64(i int) uint64 {
	if r.seenU64 == nil {
		r.seenU64 = map[uint64]struct{}{}
	}
	for {
		var v uint64
		switch r.next() % 5 {
		case 0:
			v = 0
		case 1:
			v = ^uint64(0)
		case 2:
			v = 1 << 32
		default:
			v = r.next()
		}
		if _, ok := r.seenU64[v]; !ok {
			r.seenU64[v] = struct{}{}
			return v
		}
	}
}
func bwHex(r *bwRNG, n int) string {
	b := make([]byte, n)
	for i := range b {
		b[i] = byte(r.next() >> ((i % 8) * 8))
	}
	return hex.EncodeToString(b)
}
func (r *bwRNG) addr() string {
	if r.seenAddr == nil {
		r.seenAddr = map[string]struct{}{}
	}
	for {
		b := make([]byte, 20)
		for i := range b {
			b[i] = byte(r.next() >> ((i % 8) * 8))
		}
		s := "0x" + hex.EncodeToString(b)
		if _, ok := r.seenAddr[s]; !ok {
			r.seenAddr[s] = struct{}{}
			return s
		}
	}
}
func (r *bwRNG) distinctU32(max uint32, used map[uint32]struct{}) uint32 {
	for {
		v := uint32(r.next() % uint64(max))
		if _, ok := used[v]; !ok {
			used[v] = struct{}{}
			return v
		}
	}
}
func bwVarint(o []byte, v uint64) []byte {
	for v >= 0x80 {
		o = append(o, byte(v)|0x80)
		v >>= 7
	}
	return append(o, byte(v))
}
func bwKey(o []byte, t uint32, w byte) []byte { return bwVarint(o, uint64(t<<3)|uint64(w)) }
func bwBytes(o []byte, t uint32, b []byte) []byte {
	o = bwKey(o, t, 2)
	o = bwVarint(o, uint64(len(b)))
	return append(o, b...)
}
func bwString(o []byte, t uint32, s string) []byte {
	if s != "" {
		o = bwBytes(o, t, []byte(s))
	}
	return o
}
func bwScalar(o []byte, t uint32, v uint64) []byte {
	if v != 0 {
		o = bwKey(o, t, 0)
		o = bwVarint(o, v)
	}
	return o
}
func bwPresent(o []byte, t uint32, v uint64) []byte { o = bwKey(o, t, 0); return bwVarint(o, v) }
func bwRaw(o []byte, t uint32, s string) []byte {
	if s != "" {
		b, _ := hex.DecodeString(strings.TrimPrefix(s, "0x"))
		o = bwBytes(o, t, b)
	}
	return o
}
func bwMsg(o []byte, t uint32, b []byte) []byte { return bwBytes(o, t, b) }
func bwAmount(o []byte, t uint32, a Amount) []byte {
	b, _ := a.Bytes()
	return bwMsg(o, t, bwBytes(nil, 1, b))
}
func bwAmounts(o []byte, t uint32, v []Amount) []byte {
	for _, a := range v {
		o = bwAmount(o, t, a)
	}
	return o
}

func bwEncodeSchedule(s *ManagedV2Schedule) []byte {
	if s == nil {
		return nil
	}
	o := bwAmount(nil, 1, s.PoolStateWord)
	for _, t := range s.Tokens {
		b := bwString(nil, 1, t.Token)
		b = bwAmount(b, 2, t.StateWord)
		o = bwMsg(o, 2, b)
	}
	return o
}
func bwEncodeBPT(s *ManagedV2BptState) []byte {
	if s == nil {
		return nil
	}
	o := bwPresent(nil, 1, boolUint(s.JoinExitEnabled))
	o = bwAmount(o, 2, s.MinimumBPTLocked)
	o = bwPresent(o, 3, s.BPTLastChangeBlock)
	for _, m := range s.AllowlistMembers {
		b := bwString(nil, 1, m.Address)
		b = bwPresent(b, 2, boolUint(m.Allowed))
		o = bwMsg(o, 4, b)
	}
	return o
}
func bwEncodeCircuit(s *ManagedV2CircuitState) []byte {
	if s == nil {
		return nil
	}
	o := []byte{}
	for _, t := range s.Tokens {
		b := bwString(nil, 1, t.Token)
		for tag, a := range []Amount{t.StateWord, t.ReferenceBPTPrice, t.ReferenceWeight, t.LowerPercentage, t.UpperPercentage, t.LowerBPTPriceBound, t.UpperBPTPriceBound} {
			b = bwAmount(b, uint32(tag+2), a)
		}
		o = bwMsg(o, 1, b)
	}
	return o
}
func bwEncodeManagedV2(s *BalancerManagedV2State) []byte {
	o := []byte{}
	o = bwPresent(o, 1, s.Timestamp)
	o = bwPresent(o, 2, s.BlockNumber)
	o = bwRaw(o, 3, s.BlockHash)
	o = bwString(o, 4, s.Factory)
	o = bwRaw(o, 5, s.FactoryCodeSHA256)
	o = bwRaw(o, 6, s.PoolRuntimeTemplateSHA256)
	o = bwString(o, 7, s.FeeProvider)
	o = bwRaw(o, 8, s.FeeProviderCodeSHA256)
	o = bwString(o, 9, s.ProtocolCollector)
	o = bwRaw(o, 10, s.ProtocolCollectorCodeSHA256)
	for _, d := range s.Dependencies {
		b := bwString(nil, 1, d.Role)
		b = bwString(b, 2, d.Address)
		b = bwRaw(b, 3, d.CodeSHA256)
		b = bwRaw(b, 4, d.TemplateSHA256)
		o = bwMsg(o, 11, b)
	}
	for tag, a := range []Amount{s.TotalSupply, s.VirtualSupply, s.ActualSupply, s.PendingAUM, s.VaultBPTCash, s.VaultBPTManaged} {
		o = bwAmount(o, uint32(tag+12), a)
	}
	o = bwPresent(o, 18, uint64(s.BPTIndex))
	o = bwString(o, 19, s.Manager)
	o = bwAmount(o, 20, s.ManagerBPTBalance)
	o = bwAmount(o, 21, s.ProtocolCollectorBPTBalance)
	o = bwAmount(o, 22, s.ManagementAUMFee)
	o = bwPresent(o, 23, uint64(s.LastCollectionTimestamp))
	o = bwAmount(o, 24, s.ProviderFeeID)
	o = bwAmount(o, 25, s.LiveProviderAUMPercentage)
	o = bwAmount(o, 26, s.CachedProtocolAUMPercentage)
	o = bwPresent(o, 27, boolUint(s.SwapsEnabled))
	o = bwPresent(o, 28, boolUint(s.Paused))
	o = bwPresent(o, 29, boolUint(s.RecoveryMode))
	o = bwPresent(o, 30, boolUint(s.AllowlistEnabled))
	o = bwPresent(o, 31, s.PauseWindowEnd)
	o = bwPresent(o, 32, s.BufferPeriodEnd)
	o = bwPresent(o, 33, s.GradualWeightEnd)
	o = bwPresent(o, 34, s.GradualFeeEnd)
	for _, v := range s.TokenInfo {
		b := bwAmount(nil, 1, v.Cash)
		b = bwAmount(b, 2, v.Managed)
		b = bwString(b, 3, v.AssetManager)
		b = bwPresent(b, 4, v.LastChangeBlock)
		b = bwPresent(b, 5, boolUint(v.CircuitBreakerEnabled))
		b = bwAmount(b, 6, v.VaultActualBalance)
		o = bwMsg(o, 35, b)
	}
	o = bwAmount(o, 36, s.VaultBPTActualBalance)
	o = bwPresent(o, 37, boolUint(s.VaultPaused))
	o = bwPresent(o, 38, s.VaultPauseWindowEnd)
	o = bwPresent(o, 39, s.VaultBufferPeriodEnd)
	if s.Schedule != nil {
		o = bwMsg(o, 40, bwEncodeSchedule(s.Schedule))
	}
	if s.BPT != nil {
		o = bwMsg(o, 41, bwEncodeBPT(s.BPT))
	}
	if s.CircuitBreakers != nil {
		o = bwMsg(o, 42, bwEncodeCircuit(s.CircuitBreakers))
	}
	return o
}

func bwManagedFixtures(t *testing.T) []*BalancerManagedV2State {
	t.Helper()
	paths := []string{"../../test/contracts/managed-v2-aum-wire.json", "../../test/contracts/managed-v2-scheduled-wire.json", "../../test/contracts/managed-v2-bpt-wire.json", "../../test/contracts/managed-v2-breaker-wire.json"}
	out := make([]*BalancerManagedV2State, 0, len(paths))
	for _, path := range paths {
		raw, e := os.ReadFile(path)
		if e != nil {
			t.Fatal(e)
		}
		var f struct {
			Snapshot Snapshot `json:"snapshot"`
		}
		if e = json.Unmarshal(raw, &f); e != nil {
			t.Fatal(e)
		}
		out = append(out, f.Snapshot.Pools[0].MultiAsset.ManagedV2)
	}
	return out
}
func bwRandomManagedV2(base *BalancerManagedV2State, r *bwRNG) *BalancerManagedV2State {
	s := *base
	s.BlockHash = "0x" + bwHex(r, 32)
	s.Factory, s.FeeProvider, s.ProtocolCollector, s.Manager = r.addr(), r.addr(), r.addr(), r.addr()
	s.FactoryCodeSHA256, s.FeeProviderCodeSHA256, s.ProtocolCollectorCodeSHA256, s.PoolRuntimeTemplateSHA256 = bwHex(r, 32), bwHex(r, 32), bwHex(r, 32), bwHex(r, 32)
	s.Dependencies = append([]ManagedV2Dependency(nil), base.Dependencies...)
	for i := range s.Dependencies {
		s.Dependencies[i].Address, s.Dependencies[i].CodeSHA256, s.Dependencies[i].TemplateSHA256 = r.addr(), bwHex(r, 32), bwHex(r, 32)
	}
	s.TokenInfo = append([]ManagedV2TokenInfo(nil), base.TokenInfo...)
	for i := range s.TokenInfo {
		s.TokenInfo[i].AssetManager = r.addr()
	}
	return &s
}

// bwWireManagedV2 intentionally bypasses Validate through the same-package
// toProto method.  Every scalar and amount is distinct so an encoder field
// swap cannot be hidden by equal fixture values.  The optional schedule/BPT/
// circuit children remain valid fixture observations because their own toProto
// methods validate packed storage words.
func bwWireManagedV2(base *BalancerManagedV2State, r *bwRNG) *BalancerManagedV2State {
	s := *base
	s.ExecutionContext = nil
	s.Timestamp, s.BlockNumber, s.VaultPauseWindowEnd, s.VaultBufferPeriodEnd = r.u64(0), r.u64(1), r.u64(2), r.u64(3)
	s.PauseWindowEnd, s.BufferPeriodEnd, s.GradualWeightEnd, s.GradualFeeEnd = r.u64(4), r.u64(5), r.u64(6), r.u64(7)
	s.LastCollectionTimestamp, s.BPTIndex = uint32(r.u64(8)), uint32(r.u64(9))
	s.BlockHash = "0x" + bwHex(r, 32)
	s.Factory, s.FeeProvider, s.ProtocolCollector, s.Manager = r.addr(), r.addr(), r.addr(), r.addr()
	s.FactoryCodeSHA256, s.FeeProviderCodeSHA256, s.ProtocolCollectorCodeSHA256, s.PoolRuntimeTemplateSHA256 = bwHex(r, 32), bwHex(r, 32), bwHex(r, 32), bwHex(r, 32)
	amounts := []*Amount{&s.VaultBPTActualBalance, &s.TotalSupply, &s.VirtualSupply, &s.ActualSupply, &s.PendingAUM, &s.VaultBPTCash, &s.VaultBPTManaged, &s.ManagerBPTBalance, &s.ProtocolCollectorBPTBalance, &s.ManagementAUMFee, &s.ProviderFeeID, &s.LiveProviderAUMPercentage, &s.CachedProtocolAUMPercentage}
	for i, a := range amounts {
		*a = r.amount(200 + i)
	}
	s.SwapsEnabled = r.next()&1 != 0
	s.Paused = r.next()&1 != 0
	s.VaultPaused = r.next()&1 != 0
	s.RecoveryMode = r.next()&1 != 0
	s.AllowlistEnabled = r.next()&1 != 0
	depN, tokenN := int(r.next()%9), int(r.next()%9)
	s.Dependencies = make([]ManagedV2Dependency, depN)
	for i := range s.Dependencies {
		s.Dependencies[i] = ManagedV2Dependency{Role: "role-" + strconv.Itoa(i), Address: r.addr(), CodeSHA256: bwHex(r, 32), TemplateSHA256: bwHex(r, 32)}
	}
	s.TokenInfo = make([]ManagedV2TokenInfo, tokenN)
	for i := range s.TokenInfo {
		s.TokenInfo[i] = ManagedV2TokenInfo{VaultActualBalance: r.amount(240 + i), Cash: r.amount(260 + i), Managed: r.amount(280 + i), AssetManager: r.addr(), LastChangeBlock: r.u64(10 + i), CircuitBreakerEnabled: r.next()&1 != 0}
	}
	return &s
}
func bwProto(v proto.Message) []byte {
	b, e := (proto.MarshalOptions{Deterministic: true}).Marshal(v)
	if e != nil {
		panic(e)
	}
	return b
}

func bwStable(r *bwRNG) *StableState {
	s := &StableState{CodeSHA256: bwHex(r, 32), Implementation: r.addr(), ImplementationCodeSHA256: bwHex(r, 32), Factory: r.addr(), FactoryCodeSHA256: bwHex(r, 32), Vault: r.addr(), VaultCodeSHA256: bwHex(r, 32), Rate0: r.amount(0), Rate1: r.amount(1), Amplification: r.amount(2), AdminFee: r.u64(0), MaxIterations: uint32(r.u64(1))}
	if r.next()&1 != 0 {
		s.PoolID = "0x" + bwHex(r, 32)
	}
	if r.next()&1 != 0 {
		s.RawBalance0 = r.amount(3)
		s.RawBalance1 = r.amount(4)
	}
	return s
}
func bwEncodeStable(s *StableState) []byte {
	o := []byte{}
	o = bwRaw(o, 1, s.CodeSHA256)
	o = bwString(o, 2, s.Implementation)
	o = bwRaw(o, 3, s.ImplementationCodeSHA256)
	o = bwString(o, 4, s.Factory)
	o = bwRaw(o, 5, s.FactoryCodeSHA256)
	o = bwString(o, 6, s.Vault)
	o = bwRaw(o, 7, s.VaultCodeSHA256)
	o = bwRaw(o, 8, s.PoolID)
	o = bwAmount(o, 9, s.Rate0)
	o = bwAmount(o, 10, s.Rate1)
	o = bwAmount(o, 11, s.Amplification)
	o = bwScalar(o, 12, s.AdminFee)
	o = bwScalar(o, 13, uint64(s.MaxIterations))
	if s.RawBalance0 != "" {
		o = bwAmount(o, 20, s.RawBalance0)
		o = bwAmount(o, 21, s.RawBalance1)
	}
	return o
}

func bwWeighted(r *bwRNG) *WeightedState {
	return &WeightedState{CodeSHA256: bwHex(r, 32), Vault: r.addr(), VaultCodeSHA256: bwHex(r, 32), PoolID: "0x" + bwHex(r, 32), Scaling0: r.amount(0), Scaling1: r.amount(1), Weight0: r.amount(2), Weight1: r.amount(3), Token0CodeSHA256: bwHex(r, 32), Token1CodeSHA256: bwHex(r, 32)}
}
func bwEncodeWeighted(s *WeightedState) []byte {
	o := []byte{}
	o = bwRaw(o, 1, s.CodeSHA256)
	o = bwString(o, 2, s.Vault)
	o = bwRaw(o, 3, s.VaultCodeSHA256)
	o = bwRaw(o, 4, s.PoolID)
	o = bwAmount(o, 5, s.Scaling0)
	o = bwAmount(o, 6, s.Scaling1)
	o = bwAmount(o, 7, s.Weight0)
	o = bwAmount(o, 8, s.Weight1)
	o = bwRaw(o, 9, s.Token0CodeSHA256)
	o = bwRaw(o, 10, s.Token1CodeSHA256)
	return o
}

func bwManaged(r *bwRNG) *BalancerManagedState {
	return &BalancerManagedState{TotalSupply: r.amount(0), ProtocolSwapFee: r.amount(1), ManagementSwapFee: r.amount(2), Owner: r.addr(), ProtocolCollector: r.addr(), OwnerBalance: r.amount(3), ProtocolCollectorBalance: r.amount(4), Timestamp: r.u64(0), BlockNumber: r.u64(1), BlockHash: "0x" + bwHex(r, 32)}
}
func bwEncodeManaged(s *BalancerManagedState) []byte {
	o := []byte{}
	o = bwAmount(o, 1, s.TotalSupply)
	o = bwAmount(o, 2, s.ProtocolSwapFee)
	o = bwAmount(o, 3, s.ManagementSwapFee)
	o = bwString(o, 4, s.Owner)
	o = bwString(o, 5, s.ProtocolCollector)
	o = bwAmount(o, 6, s.OwnerBalance)
	o = bwAmount(o, 7, s.ProtocolCollectorBalance)
	o = bwScalar(o, 8, s.Timestamp)
	o = bwScalar(o, 9, s.BlockNumber)
	o = bwRaw(o, 10, s.BlockHash)
	return o
}

func bwComposable(r *bwRNG) *BalancerComposableV6State {
	s := &BalancerComposableV6State{TotalSupply: r.amount(0), LastJoinExitAmp: r.amount(1), LastJoinExitInvariant: r.amount(2), ProtocolSwapFee: r.amount(3), ProtocolYieldFee: r.amount(4), FeeCollector: r.addr(), CollectorBPT: r.amount(5), YieldExempt: r.next()&1 != 0}
	if r.next()&1 != 0 {
		z := r.u64(0)
		s.RateSnapshotTimestamp = &z
	}
	for i := 0; i < int(r.next()%9); i++ {
		c := BalancerComposableV6RateCache{TokenIndex: uint32(r.next()), Provider: r.addr(), ProviderCodeSHA256: bwHex(r, 32), Current: r.amount(6 + i), Old: r.amount(8 + i), Duration: uint32(r.u64(2)), Expires: uint32(r.u64(3))}
		if r.next()&1 != 0 {
			c.ObservedRefreshRate = r.amount(10 + i)
		}
		s.RateCaches = append(s.RateCaches, c)
	}
	return s
}
func bwEncodeComposable(s *BalancerComposableV6State) []byte {
	o := []byte{}
	for i, a := range []Amount{s.TotalSupply, s.LastJoinExitAmp, s.LastJoinExitInvariant, s.ProtocolSwapFee, s.ProtocolYieldFee} {
		o = bwAmount(o, uint32(i+1), a)
	}
	o = bwString(o, 6, s.FeeCollector)
	o = bwAmount(o, 7, s.CollectorBPT)
	o = bwPresent(o, 8, boolUint(s.YieldExempt))
	for _, c := range s.RateCaches {
		b := []byte{}
		b = bwScalar(b, 1, uint64(c.TokenIndex))
		b = bwString(b, 2, c.Provider)
		b = bwRaw(b, 3, c.ProviderCodeSHA256)
		b = bwAmount(b, 4, c.Current)
		b = bwAmount(b, 5, c.Old)
		b = bwPresent(b, 6, uint64(c.Duration))
		b = bwPresent(b, 7, uint64(c.Expires))
		if c.ObservedRefreshRate != "" {
			b = bwAmount(b, 8, c.ObservedRefreshRate)
		}
		o = bwMsg(o, 9, b)
	}
	if s.RateSnapshotTimestamp != nil {
		o = bwPresent(o, 10, *s.RateSnapshotTimestamp)
	}
	return o
}
func boolUint(v bool) uint64 {
	if v {
		return 1
	}
	return 0
}

func bwMulti(r *bwRNG, v2 *BalancerManagedV2State, mask int) *MultiAssetState {
	s := &MultiAssetState{CodeSHA256: bwHex(r, 32), Vault: r.addr(), VaultCodeSHA256: bwHex(r, 32), PoolID: "0x" + bwHex(r, 32), Amplification: r.amount(0), AdminFee: r.u64(0), Assets: []MultiAsset{}, Weights: []Amount{}}
	for i := 0; i < int(r.next()%9); i++ {
		s.Assets = append(s.Assets, MultiAsset{Token: r.addr(), Balance: r.amount(i + 1), Scaling: r.amount(i + 3), CodeSHA256: bwHex(r, 32)})
	}
	for i := 0; i < int(r.next()%9); i++ {
		s.Weights = append(s.Weights, r.amount(i+20))
	}
	if mask&1 != 0 {
		s.CurveNG = bwNG(r)
	}
	if mask&2 != 0 {
		s.ManagedFees = bwManaged(r)
	}
	if mask&4 != 0 {
		s.CurveMeta = bwMeta(r)
	}
	if mask&8 != 0 {
		s.CurveCrypto = bwCrypto(r)
	}
	if mask&16 != 0 {
		s.ManagedV2 = v2
	}
	if mask&32 != 0 {
		s.ComposableV6 = bwComposable(r)
	}
	return s
}
func bwEncodeMulti(s *MultiAssetState) []byte {
	o := []byte{}
	o = bwRaw(o, 1, s.CodeSHA256)
	o = bwString(o, 2, s.Vault)
	o = bwRaw(o, 3, s.VaultCodeSHA256)
	o = bwRaw(o, 4, s.PoolID)
	for _, a := range s.Assets {
		b := []byte{}
		b = bwString(b, 1, a.Token)
		b = bwAmount(b, 2, a.Balance)
		b = bwAmount(b, 3, a.Scaling)
		b = bwRaw(b, 4, a.CodeSHA256)
		o = bwMsg(o, 5, b)
	}
	o = bwAmounts(o, 6, s.Weights)
	o = bwAmount(o, 7, s.Amplification)
	o = bwScalar(o, 8, s.AdminFee)
	if s.CurveNG != nil {
		o = bwMsg(o, 9, bwEncodeNG(s.CurveNG))
	}
	if s.ManagedFees != nil {
		o = bwMsg(o, 10, bwEncodeManaged(s.ManagedFees))
	}
	if s.CurveMeta != nil {
		o = bwMsg(o, 11, bwEncodeMeta(s.CurveMeta))
	}
	if s.CurveCrypto != nil {
		o = bwMsg(o, 12, bwEncodeCrypto(s.CurveCrypto))
	}
	if s.ManagedV2 != nil {
		o = bwMsg(o, 13, bwEncodeManagedV2(s.ManagedV2))
	}
	if s.ComposableV6 != nil {
		o = bwMsg(o, 14, bwEncodeComposable(s.ComposableV6))
	}
	return o
}

func bwIdentity(o []byte, t uint32, address, code string) []byte {
	b := []byte{}
	b = bwString(b, 1, address)
	b = bwRaw(b, 2, code)
	return bwMsg(o, t, b)
}
func bwTrident(r *bwRNG) *TridentState {
	s := &TridentState{PoolCodeSHA256: bwHex(r, 32), Factory: TridentContractIdentity{Address: r.addr(), CodeSHA256: bwHex(r, 32)}, MasterDeployer: TridentContractIdentity{Address: r.addr(), CodeSHA256: bwHex(r, 32)}, BentoBox: TridentContractIdentity{Address: r.addr(), CodeSHA256: bwHex(r, 32)}, Fee: uint32(r.next() % 10001), TWAP: r.next()&1 != 0, BlockHash: "0x" + bwHex(r, 32), TimestampMS: (r.u64(0) / 1000) * 1000}
	if !s.TWAP {
		s.BlockTimestampLast = 0
	} else {
		s.BlockTimestampLast = uint32(r.next())
	}
	for i := 0; i < 2; i++ {
		// Admission constrains reserve <= balance <= base and the first five
		// words to 112/128-bit values.  Draw each word independently while
		// retaining those inequalities and avoiding equal same-type fields.
		baseN := uint64(1_000_000_000_000_000_000) + r.next()%1_000_000_000_000
		balanceN := baseN - 2 - r.next()%100_000_000_000
		reserveN := balanceN - 1 - r.next()%100_000_000_000
		elasticN := uint64(2_000_000_000_000_000_000) + r.next()%1_000_000_000_000
		liquidN := uint64(300_000_000_000_000_000) + r.next()%100_000_000_000
		price := r.amount(100 + i)
		if !s.TWAP {
			price = "0"
		}
		if price == Amount(strconv.FormatUint(baseN, 10)) || price == Amount(strconv.FormatUint(balanceN, 10)) || price == Amount(strconv.FormatUint(reserveN, 10)) {
			price = Amount(strconv.FormatUint(liquidN+1, 10))
		}
		s.Tokens[i] = TridentBentoTokenState{TokenCodeSHA256: bwHex(r, 32), ReserveShares: Amount(strconv.FormatUint(reserveN, 10)), BalanceShares: Amount(strconv.FormatUint(balanceN, 10)), Elastic: Amount(strconv.FormatUint(elasticN, 10)), Base: Amount(strconv.FormatUint(baseN, 10)), LiquidBalance: Amount(strconv.FormatUint(liquidN, 10)), PriceCumulativeLast: price}
		if r.next()&1 != 0 {
			s.Tokens[i].Implementation = &TridentContractIdentity{Address: r.addr(), CodeSHA256: bwHex(r, 32)}
		}
	}
	if !s.TWAP {
		for i := range s.Tokens {
			s.Tokens[i].PriceCumulativeLast = "0"
		}
	}
	return s
}
func bwEncodeTrident(s *TridentState) []byte {
	o := []byte{}
	o = bwRaw(o, 1, s.PoolCodeSHA256)
	o = bwIdentity(o, 2, s.Factory.Address, s.Factory.CodeSHA256)
	o = bwIdentity(o, 3, s.MasterDeployer.Address, s.MasterDeployer.CodeSHA256)
	o = bwIdentity(o, 4, s.BentoBox.Address, s.BentoBox.CodeSHA256)
	for _, t := range s.Tokens {
		b := []byte{}
		b = bwRaw(b, 1, t.TokenCodeSHA256)
		for tag, a := range []Amount{t.ReserveShares, t.BalanceShares, t.Elastic, t.Base, t.LiquidBalance, t.PriceCumulativeLast} {
			b = bwAmount(b, uint32(tag+2), a)
		}
		if t.Implementation != nil {
			b = bwIdentity(b, 8, t.Implementation.Address, t.Implementation.CodeSHA256)
		}
		o = bwMsg(o, 5, b)
	}
	o = bwPresent(o, 6, uint64(s.Fee))
	o = bwPresent(o, 7, boolUint(s.TWAP))
	o = bwPresent(o, 8, uint64(s.BlockTimestampLast))
	o = bwRaw(o, 9, s.BlockHash)
	o = bwPresent(o, 10, s.TimestampMS)
	return o
}

func TestBalancerAndTridentRandomWireIndependent(t *testing.T) {
	managedFixtures := bwManagedFixtures(t)
	var multiMasks [64]bool
	var managedBoolDiff [5][5]bool
	for seed := 0; seed < 256; seed++ {
		r := &bwRNG{x: uint64(seed) * 0x517cc1b727220a95}
		s := bwStable(r)
		p, e := StableToProto(s)
		if e != nil {
			t.Fatal(seed, e)
		}
		got, want := bwProto(p), bwEncodeStable(s)
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("stable %d wire", seed)
		}
		q := new(pb.StableState)
		_ = proto.Unmarshal(want, q)
		back, e := StableFromProto(q)
		if e != nil || !reflect.DeepEqual(back, s) {
			t.Fatalf("stable %d roundtrip %v", seed, e)
		}
		w := bwWeighted(r)
		wp, e := WeightedToProto(w)
		if e != nil {
			t.Fatal(seed, e)
		}
		got, want = bwProto(wp), bwEncodeWeighted(w)
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("weighted %d wire", seed)
		}
		wq := new(pb.WeightedState)
		_ = proto.Unmarshal(want, wq)
		wb, e := WeightedFromProto(wq)
		if e != nil || !reflect.DeepEqual(wb, w) {
			t.Fatalf("weighted %d roundtrip %v", seed, e)
		}
		m := bwManaged(r)
		mp, e := ManagedFeesToProto(m)
		if e != nil {
			t.Fatal(seed, e)
		}
		got, want = bwProto(mp), bwEncodeManaged(m)
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("managed fee %d wire", seed)
		}
		mq := new(pb.BalancerManagedState)
		_ = proto.Unmarshal(want, mq)
		mb, e := ManagedFeesFromProto(mq)
		if e != nil || !reflect.DeepEqual(mb, m) {
			t.Fatalf("managed fee %d roundtrip %v", seed, e)
		}
		c := bwComposable(r)
		cp, e := composableV6ToProto(c)
		if e != nil {
			t.Fatal(seed, e)
		}
		got, want = bwProto(cp), bwEncodeComposable(c)
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("composable %d wire", seed)
		}
		cq := new(pb.BalancerComposableV6State)
		_ = proto.Unmarshal(want, cq)
		cb, e := composableV6FromProto(cq)
		if e != nil || !reflect.DeepEqual(cb, c) {
			t.Fatalf("composable %d roundtrip %v", seed, e)
		}
		managed := bwRandomManagedV2(managedFixtures[seed%len(managedFixtures)], r)
		mask := seed % 64
		multiMasks[mask] = true
		a := bwMulti(r, managed, mask)
		if len(a.Assets) > 8 || len(a.Weights) > 8 {
			t.Fatalf("multi asset seed %d generated out-of-range vectors", seed)
		}
		ap, e := MultiAssetToProto(a)
		if e != nil {
			t.Fatal(seed, e)
		}
		got, want = bwProto(ap), bwEncodeMulti(a)
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("multi asset %d wire", seed)
		}
		aq := new(pb.MultiAssetState)
		_ = proto.Unmarshal(want, aq)
		ab, e := MultiAssetFromProto(aq)
		if e != nil || !reflect.DeepEqual(ab, a) {
			t.Fatalf("multi asset %d roundtrip %v assets=%v weights=%v crypto=%v meta=%v ng=%v managed=%v v6=%v got=%#v want=%#v", seed, e, reflect.DeepEqual(ab.Assets, a.Assets), reflect.DeepEqual(ab.Weights, a.Weights), reflect.DeepEqual(ab.CurveCrypto, a.CurveCrypto), reflect.DeepEqual(ab.CurveMeta, a.CurveMeta), reflect.DeepEqual(ab.CurveNG, a.CurveNG), reflect.DeepEqual(ab.ManagedFees, a.ManagedFees), reflect.DeepEqual(ab.ComposableV6, a.ComposableV6), ab, a)
		}
		mv := bwWireManagedV2(managedFixtures[seed%len(managedFixtures)], r)
		managedBools := [...]bool{mv.SwapsEnabled, mv.Paused, mv.VaultPaused, mv.RecoveryMode, mv.AllowlistEnabled}
		for i := 0; i < len(managedBools); i++ {
			for j := i + 1; j < len(managedBools); j++ {
				if managedBools[i] != managedBools[j] {
					managedBoolDiff[i][j] = true
				}
			}
		}
		mw, e := mv.toProto()
		if e != nil {
			t.Fatalf("managed v2 %d to proto %v", seed, e)
		}
		got, want = bwProto(mw), bwEncodeManagedV2(mv)
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("managed v2 %d wire", seed)
		}
		valid := bwRandomManagedV2(managedFixtures[seed%len(managedFixtures)], r)
		validWire, e := ManagedV2ToProto(valid)
		if e != nil {
			t.Fatalf("managed v2 valid %d to proto %v", seed, e)
		}
		independentValid := bwEncodeManagedV2(valid)
		if !bytes.Equal(bwProto(validWire), independentValid) {
			t.Fatalf("managed v2 valid %d independent bytes", seed)
		}
		mvq := new(pb.BalancerManagedV2State)
		_ = proto.Unmarshal(independentValid, mvq)
		mb2, e := ManagedV2FromProto(mvq)
		if e != nil || !reflect.DeepEqual(mb2, valid) {
			t.Fatalf("managed v2 %d decode roundtrip %v", seed, e)
		}
		tr := bwTrident(r)
		tp, e := tridentToProto(tr)
		if e != nil {
			t.Fatalf("trident %d to proto %v", seed, e)
		}
		got, want = bwProto(tp), bwEncodeTrident(tr)
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("trident %d wire", seed)
		}
		tq := new(pb.TridentConstantProductState)
		_ = proto.Unmarshal(want, tq)
		tb, e := tridentFromProto(tq)
		if e != nil || !reflect.DeepEqual(tb, tr) {
			t.Fatalf("trident %d roundtrip %v", seed, e)
		}
	}
	for mask, seen := range multiMasks {
		if !seen {
			t.Fatalf("multi asset optional mask %d never generated", mask)
		}
	}
	for i := 0; i < 5; i++ {
		for j := i + 1; j < 5; j++ {
			if !managedBoolDiff[i][j] {
				t.Fatalf("ManagedV2 bool pair %d/%d never differed", i, j)
			}
		}
	}
}

func TestBalancerAndTridentWireRejectsRequiredFieldsAndWidths(t *testing.T) {
	r := &bwRNG{x: 1}
	s, _ := StableToProto(bwStable(r))
	s.CodeSha256 = []byte{1}
	if _, e := StableFromProto(s); e == nil || e.Error() != "STABLE_DIGEST_WIDTH" {
		t.Fatalf("stable digest %v", e)
	}
	w, _ := WeightedToProto(bwWeighted(r))
	w.Scaling0.Uint256Be = []byte{1}
	if _, e := WeightedFromProto(w); e == nil || e.Error() != "UINT256_REQUIRES_32_BE_BYTES" {
		t.Fatalf("weighted amount %v", e)
	}
	negative := bwWeighted(r)
	negative.Scaling0 = "-1"
	if _, e := WeightedToProto(negative); e == nil || e.Error() != "INVALID_AMOUNT" {
		t.Fatalf("negative amount %v", e)
	}
	m, _ := ManagedFeesToProto(bwManaged(r))
	m.TotalSupply = nil
	if _, e := ManagedFeesFromProto(m); e == nil || e.Error() != "MANAGED_FEE_AMOUNT_REQUIRED" {
		t.Fatalf("managed amount %v", e)
	}
	c, _ := composableV6ToProto(bwComposable(r))
	c.YieldExempt = nil
	if _, e := composableV6FromProto(c); e == nil || e.Error() != "COMPOSABLE_V6_EXEMPTION_REQUIRED" {
		t.Fatalf("composable optional %v", e)
	}
	tt := bwTrident(r)
	p, e := tridentToProto(tt)
	if e != nil {
		t.Fatal(e)
	}
	p.Fee = nil
	if _, e := tridentFromProto(p); e == nil || e.Error() != "TRIDENT_WIRE_FIELDS" {
		t.Fatalf("trident missing %v", e)
	}
	tt = bwTrident(r)
	p, e = tridentToProto(tt)
	if e != nil {
		t.Fatal(e)
	}
	p.Tokens[0].ReserveShares.Uint256Be = []byte{1}
	if _, e := tridentFromProto(p); e == nil || e.Error() != "UINT256_REQUIRES_32_BE_BYTES" {
		t.Fatalf("trident width %v", e)
	}
	dup := bwTrident(r)
	raw, e := tridentToProto(dup)
	if e != nil {
		t.Fatal(e)
	}
	bytes := append([]byte{}, bwEncodeTrident(dup)...)
	bytes = append(bytes, bwPresent(nil, 6, 123)...)
	decoded := new(pb.TridentConstantProductState)
	if e = proto.Unmarshal(bytes, decoded); e != nil {
		t.Fatal(e)
	}
	got, e := tridentFromProto(decoded)
	if e != nil || got.Fee != 123 {
		t.Fatalf("duplicate scalar got=%v err=%v", got, e)
	}
	_ = raw
}

func TestManagedV2WireRequiredWidthTable(t *testing.T) {
	fixtures := bwManagedFixtures(t)
	base, e := ManagedV2ToProto(fixtures[0])
	if e != nil {
		t.Fatal(e)
	}
	cases := []struct {
		name  string
		clear func(*pb.BalancerManagedV2State)
		want  string
	}{
		{"timestamp", func(v *pb.BalancerManagedV2State) { v.Timestamp = nil }, "MANAGED_V2_SCALAR_REQUIRED"}, {"block_number", func(v *pb.BalancerManagedV2State) { v.BlockNumber = nil }, "MANAGED_V2_SCALAR_REQUIRED"},
		{"block_hash", func(v *pb.BalancerManagedV2State) { v.BlockHash = []byte{1} }, "MANAGED_V2_HASH_WIDTH"}, {"factory_hash", func(v *pb.BalancerManagedV2State) { v.FactoryCodeSha256 = []byte{1} }, "MANAGED_V2_HASH_WIDTH"}, {"runtime_hash", func(v *pb.BalancerManagedV2State) { v.PoolRuntimeTemplateSha256 = []byte{1} }, "MANAGED_V2_HASH_WIDTH"}, {"fee_provider_hash", func(v *pb.BalancerManagedV2State) { v.FeeProviderCodeSha256 = []byte{1} }, "MANAGED_V2_HASH_WIDTH"}, {"collector_hash", func(v *pb.BalancerManagedV2State) { v.ProtocolCollectorCodeSha256 = []byte{1} }, "MANAGED_V2_HASH_WIDTH"},
		{"vault_actual", func(v *pb.BalancerManagedV2State) { v.VaultBptActualBalance = nil }, "MANAGED_V2_AMOUNT_REQUIRED"}, {"total_supply", func(v *pb.BalancerManagedV2State) { v.TotalSupply = nil }, "MANAGED_V2_AMOUNT_REQUIRED"}, {"virtual_supply", func(v *pb.BalancerManagedV2State) { v.VirtualSupply = nil }, "MANAGED_V2_AMOUNT_REQUIRED"}, {"actual_supply", func(v *pb.BalancerManagedV2State) { v.ActualSupply = nil }, "MANAGED_V2_AMOUNT_REQUIRED"}, {"pending_aum", func(v *pb.BalancerManagedV2State) { v.PendingAum = nil }, "MANAGED_V2_AMOUNT_REQUIRED"}, {"vault_cash", func(v *pb.BalancerManagedV2State) { v.VaultBptCash = nil }, "MANAGED_V2_AMOUNT_REQUIRED"}, {"vault_managed", func(v *pb.BalancerManagedV2State) { v.VaultBptManaged = nil }, "MANAGED_V2_AMOUNT_REQUIRED"}, {"manager_balance", func(v *pb.BalancerManagedV2State) { v.ManagerBptBalance = nil }, "MANAGED_V2_AMOUNT_REQUIRED"}, {"collector_balance", func(v *pb.BalancerManagedV2State) { v.ProtocolCollectorBptBalance = nil }, "MANAGED_V2_AMOUNT_REQUIRED"}, {"aum_fee", func(v *pb.BalancerManagedV2State) { v.ManagementAumFee = nil }, "MANAGED_V2_AMOUNT_REQUIRED"}, {"provider_fee", func(v *pb.BalancerManagedV2State) { v.ProviderFeeId = nil }, "MANAGED_V2_AMOUNT_REQUIRED"}, {"live_percentage", func(v *pb.BalancerManagedV2State) { v.LiveProviderAumPercentage = nil }, "MANAGED_V2_AMOUNT_REQUIRED"}, {"cached_percentage", func(v *pb.BalancerManagedV2State) { v.CachedProtocolAumPercentage = nil }, "MANAGED_V2_AMOUNT_REQUIRED"},
		{"bpt_index", func(v *pb.BalancerManagedV2State) { v.BptIndex = nil }, "MANAGED_V2_SCALAR_REQUIRED"}, {"last_collection", func(v *pb.BalancerManagedV2State) { v.LastCollectionTimestamp = nil }, "MANAGED_V2_SCALAR_REQUIRED"}, {"swaps_enabled", func(v *pb.BalancerManagedV2State) { v.SwapsEnabled = nil }, "MANAGED_V2_SCALAR_REQUIRED"}, {"paused", func(v *pb.BalancerManagedV2State) { v.Paused = nil }, "MANAGED_V2_SCALAR_REQUIRED"}, {"vault_paused", func(v *pb.BalancerManagedV2State) { v.VaultPaused = nil }, "MANAGED_V2_SCALAR_REQUIRED"}, {"recovery_mode", func(v *pb.BalancerManagedV2State) { v.RecoveryMode = nil }, "MANAGED_V2_SCALAR_REQUIRED"}, {"allowlist_enabled", func(v *pb.BalancerManagedV2State) { v.AllowlistEnabled = nil }, "MANAGED_V2_SCALAR_REQUIRED"}, {"pause_end", func(v *pb.BalancerManagedV2State) { v.PauseWindowEnd = nil }, "MANAGED_V2_SCALAR_REQUIRED"}, {"buffer_end", func(v *pb.BalancerManagedV2State) { v.BufferPeriodEnd = nil }, "MANAGED_V2_SCALAR_REQUIRED"}, {"gradual_weight_end", func(v *pb.BalancerManagedV2State) { v.GradualWeightEnd = nil }, "MANAGED_V2_SCALAR_REQUIRED"}, {"gradual_fee_end", func(v *pb.BalancerManagedV2State) { v.GradualFeeEnd = nil }, "MANAGED_V2_SCALAR_REQUIRED"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			v := proto.Clone(base).(*pb.BalancerManagedV2State)
			tc.clear(v)
			_, e := ManagedV2FromProto(v)
			if e == nil || e.Error() != tc.want {
				t.Fatalf("got %v want %s", e, tc.want)
			}
		})
	}
	// Amount width is checked independently for every required amount slot.
	for _, name := range []string{"vault_bpt_actual_balance", "total_supply", "virtual_supply", "actual_supply", "pending_aum", "vault_bpt_cash", "vault_bpt_managed", "manager_bpt_balance", "protocol_collector_bpt_balance", "management_aum_fee", "provider_fee_id", "live_provider_aum_percentage", "cached_protocol_aum_percentage"} {
		t.Run(name+"_width", func(t *testing.T) {
			v := proto.Clone(base).(*pb.BalancerManagedV2State)
			f := v.ProtoReflect().Descriptor().Fields().ByName(protoreflect.Name(name))
			msg := v.ProtoReflect().Mutable(f).Message()
			msg.Set(msg.Descriptor().Fields().ByName("uint256_be"), protoreflect.ValueOfBytes([]byte{1}))
			_, e := ManagedV2FromProto(v)
			if e == nil || e.Error() != "UINT256_REQUIRES_32_BE_BYTES" {
				t.Fatalf("got %v", e)
			}
		})
	}
	for _, field := range []string{"factory", "fee_provider", "protocol_collector", "manager"} {
		p, _ := ManagedV2ToProto(fixtures[0])
		q := proto.Clone(p).(*pb.BalancerManagedV2State)
		switch field {
		case "factory":
			q.Factory = "bad-address"
		case "fee_provider":
			q.FeeProvider = "bad-address"
		case "protocol_collector":
			q.ProtocolCollector = "bad-address"
		case "manager":
			q.Manager = "bad-address"
		}
		if _, e := ManagedV2FromProto(q); e == nil || e.Error() != "MANAGED_V2_IDENTITY" {
			t.Fatalf("%s got %v", field, e)
		}
	}
	if fixtures[1].Schedule != nil {
		p, _ := ManagedV2ToProto(fixtures[1])
		p.Schedule.PoolStateWord = nil
		if _, e := ManagedV2FromProto(p); e == nil || e.Error() != "MANAGED_V2_SCHEDULE_WORD_REQUIRED" {
			t.Fatalf("schedule missing %v", e)
		}
	}
	if fixtures[2].BPT != nil {
		p, _ := ManagedV2ToProto(fixtures[2])
		p.Bpt.MinimumBptLocked = nil
		if _, e := ManagedV2FromProto(p); e == nil || e.Error() != "MANAGED_V2_BPT_FIELD_REQUIRED" {
			t.Fatalf("bpt missing %v", e)
		}
	}
	if fixtures[3].CircuitBreakers != nil {
		p, _ := ManagedV2ToProto(fixtures[3])
		p.CircuitBreakers.Tokens[0].StateWord = nil
		if _, e := ManagedV2FromProto(p); e == nil || e.Error() != "MANAGED_V2_CIRCUIT_AMOUNT_REQUIRED" {
			t.Fatalf("circuit missing %v", e)
		}
	}
}

func TestBalancerFamilyRequiredFieldTables(t *testing.T) {
	t.Run("stable", func(t *testing.T) {
		base, _ := StableToProto(bwStable(&bwRNG{x: 71}))
		cases := []struct {
			name  string
			clear func(*pb.StableState)
			want  string
		}{
			{"code", func(v *pb.StableState) { v.CodeSha256 = nil }, "STABLE_DIGEST_WIDTH"}, {"rate0", func(v *pb.StableState) { v.Rate0 = nil }, "STABLE_AMOUNT_REQUIRED"}, {"rate1", func(v *pb.StableState) { v.Rate1 = nil }, "STABLE_AMOUNT_REQUIRED"}, {"amplification", func(v *pb.StableState) { v.Amplification = nil }, "STABLE_AMOUNT_REQUIRED"}, {"impl_hash", func(v *pb.StableState) { v.ImplementationCodeSha256 = []byte{1} }, "STABLE_DIGEST_WIDTH"}, {"factory_hash", func(v *pb.StableState) { v.FactoryCodeSha256 = []byte{1} }, "STABLE_DIGEST_WIDTH"}, {"vault_hash", func(v *pb.StableState) { v.VaultCodeSha256 = []byte{1} }, "STABLE_DIGEST_WIDTH"},
		}
		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				v := proto.Clone(base).(*pb.StableState)
				tc.clear(v)
				_, e := StableFromProto(v)
				if e == nil || e.Error() != tc.want {
					t.Fatalf("got %v want %s", e, tc.want)
				}
			})
		}
	})
	t.Run("weighted", func(t *testing.T) {
		base, _ := WeightedToProto(bwWeighted(&bwRNG{x: 73}))
		cases := []struct {
			name  string
			clear func(*pb.WeightedState)
			want  string
		}{
			{"code", func(v *pb.WeightedState) { v.CodeSha256 = nil }, "WEIGHTED_BYTES_WIDTH"}, {"vault_hash", func(v *pb.WeightedState) { v.VaultCodeSha256 = nil }, "WEIGHTED_BYTES_WIDTH"}, {"pool_id", func(v *pb.WeightedState) { v.PoolId = nil }, "WEIGHTED_BYTES_WIDTH"}, {"token0_hash", func(v *pb.WeightedState) { v.Token0CodeSha256 = nil }, "WEIGHTED_BYTES_WIDTH"}, {"token1_hash", func(v *pb.WeightedState) { v.Token1CodeSha256 = nil }, "WEIGHTED_BYTES_WIDTH"}, {"scaling0", func(v *pb.WeightedState) { v.Scaling0 = nil }, "WEIGHTED_AMOUNT_REQUIRED"}, {"scaling1", func(v *pb.WeightedState) { v.Scaling1 = nil }, "WEIGHTED_AMOUNT_REQUIRED"}, {"weight0", func(v *pb.WeightedState) { v.Weight0 = nil }, "WEIGHTED_AMOUNT_REQUIRED"}, {"weight1", func(v *pb.WeightedState) { v.Weight1 = nil }, "WEIGHTED_AMOUNT_REQUIRED"},
		}
		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				v := proto.Clone(base).(*pb.WeightedState)
				tc.clear(v)
				_, e := WeightedFromProto(v)
				if e == nil || e.Error() != tc.want {
					t.Fatalf("got %v want %s", e, tc.want)
				}
			})
		}
	})
	t.Run("managed_fee", func(t *testing.T) {
		base, _ := ManagedFeesToProto(bwManaged(&bwRNG{x: 79}))
		cases := []struct {
			name  string
			clear func(*pb.BalancerManagedState)
			want  string
		}{
			{"hash", func(v *pb.BalancerManagedState) { v.BlockHash = nil }, "MANAGED_FEE_BLOCK_HASH"}, {"total_supply", func(v *pb.BalancerManagedState) { v.TotalSupply = nil }, "MANAGED_FEE_AMOUNT_REQUIRED"}, {"protocol_fee", func(v *pb.BalancerManagedState) { v.ProtocolSwapFee = nil }, "MANAGED_FEE_AMOUNT_REQUIRED"}, {"management_fee", func(v *pb.BalancerManagedState) { v.ManagementSwapFee = nil }, "MANAGED_FEE_AMOUNT_REQUIRED"}, {"owner_balance", func(v *pb.BalancerManagedState) { v.OwnerBalance = nil }, "MANAGED_FEE_AMOUNT_REQUIRED"}, {"collector_balance", func(v *pb.BalancerManagedState) { v.ProtocolCollectorBalance = nil }, "MANAGED_FEE_AMOUNT_REQUIRED"},
		}
		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				v := proto.Clone(base).(*pb.BalancerManagedState)
				tc.clear(v)
				_, e := ManagedFeesFromProto(v)
				if e == nil || e.Error() != tc.want {
					t.Fatalf("got %v want %s", e, tc.want)
				}
			})
		}
	})
	t.Run("composable", func(t *testing.T) {
		base, _ := composableV6ToProto(bwComposable(&bwRNG{x: 83}))
		cases := []struct {
			name  string
			clear func(*pb.BalancerComposableV6State)
			want  string
		}{
			{"total_supply", func(v *pb.BalancerComposableV6State) { v.TotalSupply = nil }, "COMPOSABLE_V6_AMOUNT_REQUIRED"}, {"amp", func(v *pb.BalancerComposableV6State) { v.LastJoinExitAmp = nil }, "COMPOSABLE_V6_AMOUNT_REQUIRED"}, {"invariant", func(v *pb.BalancerComposableV6State) { v.LastJoinExitInvariant = nil }, "COMPOSABLE_V6_AMOUNT_REQUIRED"}, {"swap_fee", func(v *pb.BalancerComposableV6State) { v.ProtocolSwapFee = nil }, "COMPOSABLE_V6_AMOUNT_REQUIRED"}, {"yield_fee", func(v *pb.BalancerComposableV6State) { v.ProtocolYieldFee = nil }, "COMPOSABLE_V6_AMOUNT_REQUIRED"}, {"collector_bpt", func(v *pb.BalancerComposableV6State) { v.CollectorBpt = nil }, "COMPOSABLE_V6_AMOUNT_REQUIRED"}, {"yield_exempt", func(v *pb.BalancerComposableV6State) { v.YieldExempt = nil }, "COMPOSABLE_V6_EXEMPTION_REQUIRED"},
		}
		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				v := proto.Clone(base).(*pb.BalancerComposableV6State)
				tc.clear(v)
				_, e := composableV6FromProto(v)
				if e == nil || e.Error() != tc.want {
					t.Fatalf("got %v want %s", e, tc.want)
				}
			})
		}
	})
	t.Run("trident", func(t *testing.T) {
		base := bwTrident(&bwRNG{x: 89})
		wire, _ := tridentToProto(base)
		cases := []struct {
			name  string
			clear func(*pb.TridentConstantProductState)
			want  string
		}{
			{"fee", func(v *pb.TridentConstantProductState) { v.Fee = nil }, "TRIDENT_WIRE_FIELDS"}, {"twap", func(v *pb.TridentConstantProductState) { v.Twap = nil }, "TRIDENT_WIRE_FIELDS"}, {"block_timestamp", func(v *pb.TridentConstantProductState) { v.BlockTimestampLast = nil }, "TRIDENT_WIRE_FIELDS"}, {"timestamp_ms", func(v *pb.TridentConstantProductState) { v.TimestampMs = nil }, "TRIDENT_WIRE_FIELDS"}, {"factory", func(v *pb.TridentConstantProductState) { v.Factory = nil }, "TRIDENT_WIRE_FIELDS"}, {"master", func(v *pb.TridentConstantProductState) { v.MasterDeployer = nil }, "TRIDENT_WIRE_FIELDS"}, {"bento", func(v *pb.TridentConstantProductState) { v.BentoBox = nil }, "TRIDENT_WIRE_FIELDS"}, {"tokens", func(v *pb.TridentConstantProductState) { v.Tokens = nil }, "TRIDENT_WIRE_FIELDS"}, {"token_row", func(v *pb.TridentConstantProductState) { v.Tokens[0] = nil }, "TRIDENT_WIRE_TOKEN"}, {"token_amount", func(v *pb.TridentConstantProductState) { v.Tokens[0].ReserveShares = nil }, "TRIDENT_WIRE_AMOUNT"},
		}
		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				v := proto.Clone(wire).(*pb.TridentConstantProductState)
				tc.clear(v)
				_, e := tridentFromProto(v)
				if e == nil || e.Error() != tc.want {
					t.Fatalf("got %v want %s", e, tc.want)
				}
			})
		}
	})
}

func TestCodecAddressAcceptanceTable(t *testing.T) {
	s, _ := StableToProto(bwStable(&bwRNG{x: 97}))
	s.Implementation = "bad"
	if _, e := StableFromProto(s); e != nil {
		t.Fatal("stable", e)
	}
	w, _ := WeightedToProto(bwWeighted(&bwRNG{x: 99}))
	w.Vault = "bad"
	if _, e := WeightedFromProto(w); e != nil {
		t.Fatal("weighted", e)
	}
	m, _ := ManagedFeesToProto(bwManaged(&bwRNG{x: 101}))
	m.Owner = "bad"
	if _, e := ManagedFeesFromProto(m); e != nil {
		t.Fatal("managed fee", e)
	}
	c, _ := composableV6ToProto(bwComposable(&bwRNG{x: 103}))
	c.FeeCollector = "bad"
	if _, e := composableV6FromProto(c); e != nil {
		t.Fatal("composable", e)
	}
	tr, _ := tridentToProto(bwTrident(&bwRNG{x: 107}))
	tr.Factory.Address = "bad"
	if _, e := tridentFromProto(tr); e != nil {
		t.Fatal("trident", e)
	}
	cr, _ := CurveCryptoToProto(bwCrypto(&bwRNG{x: 109}))
	cr.LpToken = "bad"
	if _, e := CurveCryptoFromProto(cr); e != nil {
		t.Fatal("crypto", e)
	}
	me, _ := CurveMetaToProto(bwMeta(&bwRNG{x: 113}))
	me.BasePool = "bad"
	if _, e := CurveMetaFromProto(me); e != nil {
		t.Fatal("meta", e)
	}
	ng, _ := CurveNGToProto(bwNG(&bwRNG{x: 127}))
	if len(ng.OracleRates) > 0 {
		ng.OracleRates[0].Provider = "bad"
	}
	if _, e := CurveNGFromProto(ng); e != nil {
		t.Fatal("ng", e)
	}
}

func TestBalancerAndTridentDependencyObservationFieldsAreWireDistinct(t *testing.T) {
	base := bwTrident(&bwRNG{x: 131})
	p1 := Pool{ChainKey: "evm:1", PoolID: "0x" + strings.Repeat("1", 40), Token0: "0x" + strings.Repeat("2", 40), Token1: "0x" + strings.Repeat("3", 40), TridentConstantProduct: base}
	for _, mutate := range []func(*TridentBentoTokenState){
		func(s *TridentBentoTokenState) { s.Base = "999" },
		func(s *TridentBentoTokenState) { s.Elastic = "999" },
		func(s *TridentBentoTokenState) { s.LiquidBalance = "999" },
	} {
		copyState := *base
		copyState.Tokens = base.Tokens
		copyState.Tokens[0] = base.Tokens[0]
		mutate(&copyState.Tokens[0])
		p2 := p1
		p2.TridentConstantProduct = &copyState
		e := validateTridentDependencies([]Pool{p1, p2})
		if e == nil || e.Error() != "TRIDENT_BENTO_TOKEN_DEPENDENCY" {
			t.Fatalf("observation mutation got %v", e)
		}
	}
}
