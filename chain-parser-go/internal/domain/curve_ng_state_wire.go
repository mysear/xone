package domain

import (
	"encoding/hex"
	"errors"
	"strings"
	pb "xone/common/protoc/golang/dexpb"
)

func CurveNGToProto(s *CurveNGState) (*pb.CurveNGState, error) {
	if s == nil {
		return nil, nil
	}
	amount := func(a Amount) (*pb.Amount, error) { b, e := a.Bytes(); return &pb.Amount{Uint256Be: b}, e }
	values := func(v []Amount) ([]*pb.Amount, error) {
		out := make([]*pb.Amount, len(v))
		for i, a := range v {
			var e error
			out[i], e = amount(a)
			if e != nil {
				return nil, e
			}
		}
		return out, nil
	}
	hash, e := hex.DecodeString(strings.TrimPrefix(s.BlockHash, "0x"))
	if e != nil || len(hash) != 32 {
		return nil, errors.New("CURVE_NG_BLOCK_HASH")
	}
	stored, e := values(s.StoredBalances)
	if e != nil {
		return nil, e
	}
	admin, e := values(s.AdminBalances)
	if e != nil {
		return nil, e
	}
	prices, e := values(s.LastPricesPacked)
	if e != nil {
		return nil, e
	}
	d, e := amount(s.LastDPacked)
	if e != nil {
		return nil, e
	}
	last, e := amount(s.MALastTime)
	if e != nil {
		return nil, e
	}
	offpeg, e := amount(s.OffpegFeeMultiplier)
	if e != nil {
		return nil, e
	}
	rates := make([]*pb.CurveNGErc4626Rate, 0, len(s.Erc4626Rates))
	for _, rate := range s.Erc4626Rates {
		code, err := hex.DecodeString(rate.UnderlyingCodeSHA256)
		if err != nil || len(code) != 32 {
			return nil, errors.New("CURVE_NG_ERC4626_IDENTITY")
		}
		converted, err := amount(rate.ConvertedAssets)
		if err != nil {
			return nil, err
		}
		rates = append(rates, &pb.CurveNGErc4626Rate{
			TokenIndex: &rate.TokenIndex, UnderlyingToken: rate.UnderlyingToken,
			UnderlyingCodeSha256: code, ShareDecimals: &rate.ShareDecimals,
			UnderlyingDecimals: &rate.UnderlyingDecimals, ConvertedAssets: converted,
		})
	}
	oracles := make([]*pb.CurveNGOracleRate, 0, len(s.OracleRates))
	for _, rate := range s.OracleRates {
		if !rate.ValidSource("") {
			return nil, errors.New("CURVE_NG_ORACLE_IDENTITY")
		}
		code, _ := hex.DecodeString(rate.ProviderCodeSHA256)
		selector, _ := hex.DecodeString(rate.Selector[2:])
		observed, err := amount(rate.ObservedRate)
		if err != nil {
			return nil, err
		}
		oracles = append(oracles, &pb.CurveNGOracleRate{TokenIndex: &rate.TokenIndex, Provider: rate.Provider, ProviderCodeSha256: code,
			Selector: selector, TokenDecimals: &rate.TokenDecimals, ObservedRate: observed})
	}
	live, e := values(s.LiveBalances)
	if e != nil {
		return nil, e
	}
	var shares *pb.CurveNGStlinkShares
	if source := s.StLinkShares; source != nil {
		fields, err := values([]Amount{source.PoolShares, source.TotalShares, source.TotalStaked})
		if err != nil {
			return nil, err
		}
		index := source.TokenIndex
		shares = &pb.CurveNGStlinkShares{TokenIndex: &index, PoolShares: fields[0], TotalShares: fields[1], TotalStaked: fields[2]}
	}
	return &pb.CurveNGState{StoredBalances: stored, AdminBalances: admin, LastPricesPacked: prices, LastDPacked: d, MaLastTime: last, MaExpTime: s.MAExpTime, DMaTime: s.DMaTime, Timestamp: s.Timestamp, BlockNumber: s.BlockNumber, BlockHash: hash, OffpegFeeMultiplier: offpeg, Erc4626Rates: rates, OracleRates: oracles, RebasingTokenIndices: append([]uint32(nil), s.RebasingTokenIndices...), LiveBalances: live, StlinkShares: shares}, nil
}
func CurveNGFromProto(s *pb.CurveNGState) (*CurveNGState, error) {
	if s == nil {
		return nil, nil
	}
	amount := func(a *pb.Amount) (Amount, error) {
		if a == nil {
			return "", errors.New("CURVE_NG_AMOUNT_REQUIRED")
		}
		return AmountFromBytes(a.Uint256Be)
	}
	values := func(v []*pb.Amount) ([]Amount, error) {
		out := make([]Amount, len(v))
		for i, a := range v {
			var e error
			out[i], e = amount(a)
			if e != nil {
				return nil, e
			}
		}
		return out, nil
	}
	if len(s.BlockHash) != 32 {
		return nil, errors.New("CURVE_NG_BLOCK_HASH")
	}
	stored, e := values(s.StoredBalances)
	if e != nil {
		return nil, e
	}
	admin, e := values(s.AdminBalances)
	if e != nil {
		return nil, e
	}
	prices, e := values(s.LastPricesPacked)
	if e != nil {
		return nil, e
	}
	d, e := amount(s.LastDPacked)
	if e != nil {
		return nil, e
	}
	last, e := amount(s.MaLastTime)
	if e != nil {
		return nil, e
	}
	offpeg, e := amount(s.OffpegFeeMultiplier)
	if e != nil {
		return nil, e
	}
	var rates []CurveNGErc4626Rate
	for _, rate := range s.Erc4626Rates {
		if rate == nil || rate.TokenIndex == nil || rate.ShareDecimals == nil || rate.UnderlyingDecimals == nil || len(rate.UnderlyingCodeSha256) != 32 {
			return nil, errors.New("CURVE_NG_ERC4626_WIRE")
		}
		converted, err := amount(rate.ConvertedAssets)
		if err != nil {
			return nil, err
		}
		rates = append(rates, CurveNGErc4626Rate{
			TokenIndex: *rate.TokenIndex, UnderlyingToken: rate.UnderlyingToken,
			UnderlyingCodeSHA256: hex.EncodeToString(rate.UnderlyingCodeSha256),
			ShareDecimals:        *rate.ShareDecimals, UnderlyingDecimals: *rate.UnderlyingDecimals,
			ConvertedAssets: converted,
		})
	}
	var oracles []CurveNGOracleRate
	for _, rate := range s.OracleRates {
		if rate == nil || rate.TokenIndex == nil || rate.TokenDecimals == nil || len(rate.ProviderCodeSha256) != 32 || len(rate.Selector) != 4 {
			return nil, errors.New("CURVE_NG_ORACLE_WIRE")
		}
		observed, err := amount(rate.ObservedRate)
		if err != nil {
			return nil, err
		}
		oracles = append(oracles, CurveNGOracleRate{TokenIndex: *rate.TokenIndex, Provider: rate.Provider, ProviderCodeSHA256: hex.EncodeToString(rate.ProviderCodeSha256),
			Selector: "0x" + hex.EncodeToString(rate.Selector), TokenDecimals: *rate.TokenDecimals, ObservedRate: observed})
	}
	var live []Amount
	if len(s.LiveBalances) > 0 {
		live, e = values(s.LiveBalances)
		if e != nil {
			return nil, e
		}
	}
	var shares *CurveNGStLinkShares
	if source := s.StlinkShares; source != nil {
		if source.TokenIndex == nil {
			return nil, errors.New("CURVE_NG_STLINK_WIRE")
		}
		fields, err := values([]*pb.Amount{source.PoolShares, source.TotalShares, source.TotalStaked})
		if err != nil {
			return nil, err
		}
		shares = &CurveNGStLinkShares{TokenIndex: *source.TokenIndex, PoolShares: fields[0], TotalShares: fields[1], TotalStaked: fields[2]}
	}
	return &CurveNGState{StoredBalances: stored, AdminBalances: admin, LastPricesPacked: prices, LastDPacked: d, MALastTime: last, MAExpTime: s.MaExpTime, DMaTime: s.DMaTime, Timestamp: s.Timestamp, BlockNumber: s.BlockNumber, BlockHash: "0x" + hex.EncodeToString(s.BlockHash), OffpegFeeMultiplier: offpeg, Erc4626Rates: rates, OracleRates: oracles, RebasingTokenIndices: append([]uint32(nil), s.RebasingTokenIndices...), LiveBalances: live, StLinkShares: shares}, nil
}
