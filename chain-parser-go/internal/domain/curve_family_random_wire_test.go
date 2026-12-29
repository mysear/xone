package domain

// These tests intentionally encode the protobuf wire format locally.  The
// expected bytes do not come from a ToProto result or from generated protobuf
// messages.  Field numbers below are from state.proto lines 387-456.

import (
	"reflect"
	"testing"

	"google.golang.org/protobuf/proto"
	pb "xone/common/protoc/golang/dexpb"
)

func bwCrypto(r *bwRNG) *CurveCryptoState {
	s := &CurveCryptoState{Gamma: r.amount(0), OutFee: r.amount(1), FeeGamma: r.amount(2), AllowedExtraProfit: r.amount(3), AdjustmentStep: r.amount(4), MAHalfTime: r.u64(0), Invariant: r.amount(5), PriceScale: r.amount(6), PriceOracle: r.amount(7), LastPrices: r.amount(8), LastPricesTimestamp: r.u64(1), XCPProfit: r.amount(9), XCPProfitA: r.amount(10), VirtualPrice: r.amount(11), NotAdjusted: r.next()&1 != 0, FutureAGammaTime: r.u64(2), LPToken: r.addr(), LPTokenCodeSHA256: bwHex(r, 32), TotalSupply: r.amount(12), AdminReceiver: r.addr(), AdminReceiverBalance: r.amount(13), Timestamp: r.u64(3), BlockNumber: r.u64(4), BlockHash: "0x" + bwHex(r, 32)}
	s.RawBalances = []Amount{r.amount(14), r.amount(15)}
	if r.next()&1 != 0 {
		s.Ramp = &CurveCryptoRamp{InitialAmp: r.amount(16), InitialGamma: r.amount(17), InitialTime: r.u64(0)}
	}
	return s
}
func bwEncodeCrypto(s *CurveCryptoState) []byte {
	o := []byte{}
	for i, a := range []Amount{s.Gamma, s.OutFee, s.FeeGamma, s.AllowedExtraProfit, s.AdjustmentStep} {
		o = bwAmount(o, uint32(i+1), a)
	}
	o = bwScalar(o, 6, s.MAHalfTime)
	for tag, a := range []Amount{s.Invariant, s.PriceScale, s.PriceOracle, s.LastPrices} {
		o = bwAmount(o, uint32(tag+7), a)
	}
	o = bwScalar(o, 11, s.LastPricesTimestamp)
	for tag, a := range []Amount{s.XCPProfit, s.XCPProfitA, s.VirtualPrice} {
		o = bwAmount(o, uint32(tag+12), a)
	}
	o = bwScalar(o, 15, btoi(s.NotAdjusted))
	o = bwScalar(o, 16, s.FutureAGammaTime)
	o = bwString(o, 17, s.LPToken)
	o = bwRaw(o, 18, s.LPTokenCodeSHA256)
	o = bwAmount(o, 19, s.TotalSupply)
	o = bwString(o, 20, s.AdminReceiver)
	o = bwAmount(o, 21, s.AdminReceiverBalance)
	o = bwAmounts(o, 22, s.RawBalances)
	o = bwScalar(o, 23, s.Timestamp)
	o = bwScalar(o, 24, s.BlockNumber)
	o = bwRaw(o, 25, s.BlockHash)
	if s.Ramp != nil {
		b := []byte{}
		b = bwAmount(b, 1, s.Ramp.InitialAmp)
		b = bwAmount(b, 2, s.Ramp.InitialGamma)
		b = bwScalar(b, 3, s.Ramp.InitialTime)
		o = bwMsg(o, 26, b)
	}
	return o
}
func btoi(v bool) uint64 {
	if v {
		return 1
	}
	return 0
}

func bwMeta(r *bwRNG) *CurveMetaState {
	s := &CurveMetaState{Implementation: r.addr(), ImplementationCodeSHA256: bwHex(r, 32), BasePool: r.addr(), BasePoolCodeSHA256: bwHex(r, 32), BaseVirtualPrice: r.amount(0), Timestamp: r.u64(0), BlockNumber: r.u64(1), BlockHash: "0x" + bwHex(r, 32), StoredBalances: []Amount{}, AdminBalances: []Amount{}}
	for i := 0; i < int(r.next()%9); i++ {
		s.StoredBalances = append(s.StoredBalances, r.amount(i+1))
	}
	for i := 0; i < int(r.next()%9); i++ {
		s.AdminBalances = append(s.AdminBalances, r.amount(i+10))
	}
	if r.next()&1 != 0 {
		b := &CurveMetaBasePoolState{Amplification: r.amount(20), Fee: r.u64(2), AdminFee: r.u64(3), TotalSupply: r.amount(21), Balances: []Amount{}, AdminBalances: []Amount{}, Rates: []Amount{}}
		for i := 0; i < int(r.next()%9); i++ {
			b.Balances = append(b.Balances, r.amount(i+22))
		}
		for i := 0; i < int(r.next()%9); i++ {
			b.AdminBalances = append(b.AdminBalances, r.amount(i+31))
		}
		for i := 0; i < int(r.next()%9); i++ {
			b.Rates = append(b.Rates, r.amount(i+40))
		}
		s.BasePoolState = b
	}
	return s
}
func bwEncodeMeta(s *CurveMetaState) []byte {
	o := []byte{}
	o = bwString(o, 1, s.BasePool)
	o = bwRaw(o, 2, s.BasePoolCodeSHA256)
	o = bwAmount(o, 3, s.BaseVirtualPrice)
	o = bwAmounts(o, 4, s.StoredBalances)
	o = bwAmounts(o, 5, s.AdminBalances)
	o = bwScalar(o, 6, s.Timestamp)
	o = bwScalar(o, 7, s.BlockNumber)
	o = bwRaw(o, 8, s.BlockHash)
	o = bwString(o, 9, s.Implementation)
	o = bwRaw(o, 10, s.ImplementationCodeSHA256)
	if s.BasePoolState != nil {
		b := []byte{}
		b = bwAmounts(b, 1, s.BasePoolState.Balances)
		b = bwAmounts(b, 2, s.BasePoolState.AdminBalances)
		b = bwAmounts(b, 3, s.BasePoolState.Rates)
		b = bwAmount(b, 4, s.BasePoolState.Amplification)
		b = bwScalar(b, 5, s.BasePoolState.Fee)
		b = bwScalar(b, 6, s.BasePoolState.AdminFee)
		b = bwAmount(b, 7, s.BasePoolState.TotalSupply)
		o = bwMsg(o, 11, b)
	}
	return o
}

func bwNG(r *bwRNG) *CurveNGState {
	s := &CurveNGState{LastDPacked: r.amount(0), MALastTime: r.amount(1), MAExpTime: r.u64(0), DMaTime: r.u64(1), Timestamp: r.u64(2), BlockNumber: r.u64(3), BlockHash: "0x" + bwHex(r, 32), OffpegFeeMultiplier: r.amount(2), StoredBalances: []Amount{}, AdminBalances: []Amount{}, LastPricesPacked: []Amount{}, RebasingTokenIndices: []uint32{0, uint32(r.next()), ^uint32(0)}}
	for i := 0; i < int(r.next()%9); i++ {
		s.StoredBalances = append(s.StoredBalances, r.amount(i+3))
	}
	for i := 0; i < int(r.next()%9); i++ {
		s.AdminBalances = append(s.AdminBalances, r.amount(i+12))
	}
	for i := 0; i < int(r.next()%9); i++ {
		s.LastPricesPacked = append(s.LastPricesPacked, r.amount(i+21))
	}
	for i := 0; i < int(r.next()%9); i++ {
		s.LiveBalances = append(s.LiveBalances, r.amount(i+30))
	}
	idxSeen, decSeen, oracleIdxSeen, oracleDecSeen := map[uint32]struct{}{}, map[uint32]struct{}{}, map[uint32]struct{}{}, map[uint32]struct{}{}
	for i := 0; i < int(r.next()%9); i++ {
		share := r.distinctU32(19, decSeen)
		underlying := r.distinctU32(19, decSeen)
		s.Erc4626Rates = append(s.Erc4626Rates, CurveNGErc4626Rate{TokenIndex: r.distinctU32(1000, idxSeen), UnderlyingToken: r.addr(), UnderlyingCodeSHA256: bwHex(r, 32), ShareDecimals: share, UnderlyingDecimals: underlying, ConvertedAssets: r.amount(i + 39)})
	}
	for i := 0; i < int(r.next()%9); i++ {
		s.OracleRates = append(s.OracleRates, CurveNGOracleRate{TokenIndex: r.distinctU32(1000, oracleIdxSeen), Provider: r.addr(), ProviderCodeSHA256: bwHex(r, 32), Selector: "0x" + bwHex(r, 4), TokenDecimals: r.distinctU32(19, oracleDecSeen), ObservedRate: r.amount(i + 48)})
	}
	if r.next()&1 != 0 {
		s.StLinkShares = &CurveNGStLinkShares{TokenIndex: 2, PoolShares: r.amount(11), TotalShares: r.amount(12), TotalStaked: r.amount(13)}
	}
	return s
}
func bwPackedU32(v []uint32) []byte {
	b := []byte{}
	for _, x := range v {
		b = bwVarint(b, uint64(x))
	}
	return b
}
func bwEncodeNG(s *CurveNGState) []byte {
	o := []byte{}
	o = bwAmounts(o, 1, s.StoredBalances)
	o = bwAmounts(o, 2, s.AdminBalances)
	o = bwAmounts(o, 3, s.LastPricesPacked)
	o = bwAmount(o, 4, s.LastDPacked)
	o = bwAmount(o, 5, s.MALastTime)
	o = bwScalar(o, 6, s.MAExpTime)
	o = bwScalar(o, 7, s.DMaTime)
	o = bwScalar(o, 8, s.Timestamp)
	o = bwScalar(o, 9, s.BlockNumber)
	o = bwRaw(o, 10, s.BlockHash)
	o = bwAmount(o, 11, s.OffpegFeeMultiplier)
	for _, r := range s.Erc4626Rates {
		b := []byte{}
		b = bwPresent(b, 1, uint64(r.TokenIndex))
		b = bwString(b, 2, r.UnderlyingToken)
		b = bwRaw(b, 3, r.UnderlyingCodeSHA256)
		b = bwPresent(b, 4, uint64(r.ShareDecimals))
		b = bwPresent(b, 5, uint64(r.UnderlyingDecimals))
		b = bwAmount(b, 6, r.ConvertedAssets)
		o = bwMsg(o, 12, b)
	}
	for _, r := range s.OracleRates {
		b := []byte{}
		b = bwPresent(b, 1, uint64(r.TokenIndex))
		b = bwString(b, 2, r.Provider)
		b = bwRaw(b, 3, r.ProviderCodeSHA256)
		b = bwRaw(b, 4, r.Selector)
		b = bwPresent(b, 5, uint64(r.TokenDecimals))
		b = bwAmount(b, 6, r.ObservedRate)
		o = bwMsg(o, 13, b)
	}
	if len(s.RebasingTokenIndices) > 0 {
		o = bwBytes(o, 14, bwPackedU32(s.RebasingTokenIndices))
	}
	o = bwAmounts(o, 15, s.LiveBalances)
	if s.StLinkShares != nil {
		b := []byte{}
		b = bwPresent(b, 1, uint64(s.StLinkShares.TokenIndex))
		b = bwAmount(b, 2, s.StLinkShares.PoolShares)
		b = bwAmount(b, 3, s.StLinkShares.TotalShares)
		b = bwAmount(b, 4, s.StLinkShares.TotalStaked)
		o = bwMsg(o, 16, b)
	}
	return o
}

func TestCurveFamilyRandomWireIndependent(t *testing.T) {
	for seed := 0; seed < 256; seed++ {
		r := &bwRNG{x: uint64(seed) * 0xd6e8feb86659fd93}
		c := bwCrypto(r)
		p, e := CurveCryptoToProto(c)
		if e != nil {
			t.Fatal(seed, e)
		}
		got, want := bwProto(p), bwEncodeCrypto(c)
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("crypto seed %d wire mismatch", seed)
		}
		back, e := CurveCryptoFromProto(func() *pb.CurveCryptoState {
			x := new(pb.CurveCryptoState)
			if e := proto.Unmarshal(want, x); e != nil {
				t.Fatal(e)
			}
			return x
		}())
		if e != nil || !reflect.DeepEqual(back, c) {
			t.Fatalf("crypto seed %d roundtrip %v", seed, e)
		}
		m := bwMeta(r)
		mp, e := CurveMetaToProto(m)
		if e != nil {
			t.Fatal(seed, e)
		}
		got, want = bwProto(mp), bwEncodeMeta(m)
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("meta seed %d wire mismatch", seed)
		}
		mb := new(pb.CurveMetaState)
		_ = proto.Unmarshal(want, mb)
		backm, e := CurveMetaFromProto(mb)
		if e != nil || !reflect.DeepEqual(backm, m) {
			t.Fatalf("meta seed %d roundtrip %v got=%#v want=%#v basegot=%#v basewant=%#v", seed, e, backm, m, backm.BasePoolState, m.BasePoolState)
		}
		n := bwNG(r)
		np, e := CurveNGToProto(n)
		if e != nil {
			t.Fatal(seed, e)
		}
		got, want = bwProto(np), bwEncodeNG(n)
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("ng seed %d wire mismatch\n% x\n% x", seed, got, want)
		}
		nb := new(pb.CurveNGState)
		_ = proto.Unmarshal(want, nb)
		backn, e := CurveNGFromProto(nb)
		if e != nil || !reflect.DeepEqual(backn, n) {
			t.Fatalf("ng seed %d roundtrip %v got=%#v want=%#v", seed, e, backn, n)
		}
	}
}

func TestCurveFamilyWireRejectsMissingAndBadWidths(t *testing.T) {
	r := &bwRNG{x: 1}
	c, _ := CurveCryptoToProto(bwCrypto(r))
	c.Gamma = nil
	if _, e := CurveCryptoFromProto(c); e == nil || e.Error() != "CURVE_CRYPTO_AMOUNT_REQUIRED" {
		t.Fatalf("crypto missing: %v", e)
	}
	m, _ := CurveMetaToProto(bwMeta(r))
	m.BlockHash = []byte{1}
	if _, e := CurveMetaFromProto(m); e == nil || e.Error() != "CURVE_META_BYTES_WIDTH" {
		t.Fatalf("meta hash: %v", e)
	}
	n, _ := CurveNGToProto(bwNG(r))
	n.BlockHash = []byte{1}
	if _, e := CurveNGFromProto(n); e == nil || e.Error() != "CURVE_NG_BLOCK_HASH" {
		t.Fatalf("ng hash: %v", e)
	}
	n, _ = CurveNGToProto(bwNG(r))
	n.StoredBalances = append(n.StoredBalances, &pb.Amount{Uint256Be: []byte{1}})
	if _, e := CurveNGFromProto(n); e == nil || e.Error() != "UINT256_REQUIRES_32_BE_BYTES" {
		t.Fatalf("ng amount: %v", e)
	}
}

func TestCurveFamilyWireRequiredFieldTable(t *testing.T) {
	t.Run("crypto", func(t *testing.T) {
		base, _ := CurveCryptoToProto(bwCrypto(&bwRNG{x: 9}))
		cases := []struct {
			name  string
			clear func(*pb.CurveCryptoState)
			want  string
		}{
			{"gamma", func(v *pb.CurveCryptoState) { v.Gamma = nil }, "CURVE_CRYPTO_AMOUNT_REQUIRED"}, {"out_fee", func(v *pb.CurveCryptoState) { v.OutFee = nil }, "CURVE_CRYPTO_AMOUNT_REQUIRED"}, {"fee_gamma", func(v *pb.CurveCryptoState) { v.FeeGamma = nil }, "CURVE_CRYPTO_AMOUNT_REQUIRED"}, {"allowed_extra_profit", func(v *pb.CurveCryptoState) { v.AllowedExtraProfit = nil }, "CURVE_CRYPTO_AMOUNT_REQUIRED"}, {"adjustment_step", func(v *pb.CurveCryptoState) { v.AdjustmentStep = nil }, "CURVE_CRYPTO_AMOUNT_REQUIRED"}, {"invariant", func(v *pb.CurveCryptoState) { v.Invariant = nil }, "CURVE_CRYPTO_AMOUNT_REQUIRED"}, {"price_scale", func(v *pb.CurveCryptoState) { v.PriceScale = nil }, "CURVE_CRYPTO_AMOUNT_REQUIRED"}, {"price_oracle", func(v *pb.CurveCryptoState) { v.PriceOracle = nil }, "CURVE_CRYPTO_AMOUNT_REQUIRED"}, {"last_prices", func(v *pb.CurveCryptoState) { v.LastPrices = nil }, "CURVE_CRYPTO_AMOUNT_REQUIRED"}, {"xcp_profit", func(v *pb.CurveCryptoState) { v.XcpProfit = nil }, "CURVE_CRYPTO_AMOUNT_REQUIRED"}, {"xcp_profit_a", func(v *pb.CurveCryptoState) { v.XcpProfitA = nil }, "CURVE_CRYPTO_AMOUNT_REQUIRED"}, {"virtual_price", func(v *pb.CurveCryptoState) { v.VirtualPrice = nil }, "CURVE_CRYPTO_AMOUNT_REQUIRED"}, {"total_supply", func(v *pb.CurveCryptoState) { v.TotalSupply = nil }, "CURVE_CRYPTO_AMOUNT_REQUIRED"}, {"admin_receiver_balance", func(v *pb.CurveCryptoState) { v.AdminReceiverBalance = nil }, "CURVE_CRYPTO_AMOUNT_REQUIRED"}, {"lp_hash", func(v *pb.CurveCryptoState) { v.LpTokenCodeSha256 = []byte{1} }, "CURVE_CRYPTO_BYTES_WIDTH"}, {"block_hash", func(v *pb.CurveCryptoState) { v.BlockHash = []byte{1} }, "CURVE_CRYPTO_BYTES_WIDTH"},
		}
		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				v := proto.Clone(base).(*pb.CurveCryptoState)
				tc.clear(v)
				_, e := CurveCryptoFromProto(v)
				if e == nil || e.Error() != tc.want {
					t.Fatalf("got %v want %s", e, tc.want)
				}
			})
		}
	})
	t.Run("meta", func(t *testing.T) {
		base, _ := CurveMetaToProto(bwMeta(&bwRNG{x: 11}))
		cases := []struct {
			name  string
			clear func(*pb.CurveMetaState)
			want  string
		}{
			{"base_virtual_price", func(v *pb.CurveMetaState) { v.BaseVirtualPrice = nil }, "CURVE_META_AMOUNT_REQUIRED"}, {"base_code", func(v *pb.CurveMetaState) { v.BasePoolCodeSha256 = []byte{1} }, "CURVE_META_BYTES_WIDTH"}, {"implementation_code", func(v *pb.CurveMetaState) { v.ImplementationCodeSha256 = []byte{1} }, "CURVE_META_BYTES_WIDTH"}, {"block_hash", func(v *pb.CurveMetaState) { v.BlockHash = []byte{1} }, "CURVE_META_BYTES_WIDTH"},
		}
		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				v := proto.Clone(base).(*pb.CurveMetaState)
				tc.clear(v)
				_, e := CurveMetaFromProto(v)
				if e == nil || e.Error() != tc.want {
					t.Fatalf("got %v want %s", e, tc.want)
				}
			})
		}
	})
	t.Run("ng", func(t *testing.T) {
		base, _ := CurveNGToProto(bwNG(&bwRNG{x: 13}))
		cases := []struct {
			name  string
			clear func(*pb.CurveNGState)
			want  string
		}{
			{"last_d", func(v *pb.CurveNGState) { v.LastDPacked = nil }, "CURVE_NG_AMOUNT_REQUIRED"}, {"ma_last_time", func(v *pb.CurveNGState) { v.MaLastTime = nil }, "CURVE_NG_AMOUNT_REQUIRED"}, {"offpeg", func(v *pb.CurveNGState) { v.OffpegFeeMultiplier = nil }, "CURVE_NG_AMOUNT_REQUIRED"}, {"block_hash", func(v *pb.CurveNGState) { v.BlockHash = []byte{1} }, "CURVE_NG_BLOCK_HASH"},
		}
		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				v := proto.Clone(base).(*pb.CurveNGState)
				tc.clear(v)
				_, e := CurveNGFromProto(v)
				if e == nil || e.Error() != tc.want {
					t.Fatalf("got %v want %s", e, tc.want)
				}
			})
		}
	})
}
