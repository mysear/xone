package domain

import (
	"encoding/hex"
	"errors"
	pb "xone/common/protoc/golang/dexpb"
)

func RaydiumCPMMToProto(s *RaydiumCPMMState) (*pb.RaydiumCPMMState, error) {
	if s == nil {
		return nil, nil
	}
	if e := s.validateWire(); e != nil {
		return nil, e
	}
	raw := func(v string) []byte { b, _ := hex.DecodeString(v); return b }
	out := &pb.RaydiumCPMMState{
		ProgramId: s.ProgramID, Programdata: s.Programdata, ProgramCodeSha256: raw(s.ProgramCodeSHA256), DeployedSlot: s.DeployedSlot, TokenProgramCodeSha256: raw(s.TokenProgramCodeSHA256), Authority: s.Authority, AuthorityBump: s.AuthorityBump, AmmConfig: s.AmmConfig, Vault0: s.Vault0, Vault1: s.Vault1, RawVault0: s.RawVault0, RawVault1: s.RawVault1, ProtocolFeeRate: s.ProtocolFeeRate, FundFeeRate: s.FundFeeRate, CreatorFeeRate: s.CreatorFeeRate, CreatorFeeShareRate: s.CreatorFeeShareRate, CreatorFeeOn: s.CreatorFeeOn, CreatorFeeEnabled: s.CreatorFeeEnabled, ProtocolFees0: s.ProtocolFees0, ProtocolFees1: s.ProtocolFees1, FundFees0: s.FundFees0, FundFees1: s.FundFees1, CreatorFees0: s.CreatorFees0, CreatorFees1: s.CreatorFees1, BankSlot: s.BankSlot, BankUnixTimestamp: s.BankUnixTimestamp, BankEpoch: s.BankEpoch, OpenTime: s.OpenTime, RecentEpoch: s.RecentEpoch, Mint0Decimals: s.Mint0Decimals, Mint1Decimals: s.Mint1Decimals}
	if observation := s.Observation; observation != nil {
		out.Observation = &pb.RaydiumCPMMObservationState{
			Initialized: observation.Initialized, Index: observation.Index,
			LastUpdateTimestamp: observation.LastUpdateTimestamp,
			Entries:             make([]*pb.RaydiumCPMMObservation, 0, len(observation.Entries)),
		}
		for _, entry := range observation.Entries {
			token0, err := entry.CumulativeToken0PriceX32.Bytes()
			if err != nil {
				return nil, err
			}
			token1, err := entry.CumulativeToken1PriceX32.Bytes()
			if err != nil {
				return nil, err
			}
			out.Observation.Entries = append(out.Observation.Entries, &pb.RaydiumCPMMObservation{
				BlockTimestamp:            entry.BlockTimestamp,
				CumulativeToken_0PriceX32: &pb.Amount{Uint256Be: token0},
				CumulativeToken_1PriceX32: &pb.Amount{Uint256Be: token1},
			})
		}
	}
	return out, nil
}
func RaydiumCPMMFromProto(s *pb.RaydiumCPMMState) (*RaydiumCPMMState, error) {
	if s == nil {
		return nil, nil
	}
	if len(s.ProgramCodeSha256) != 32 || len(s.TokenProgramCodeSha256) != 32 {
		return nil, errors.New("RAYDIUM_DIGEST_WIDTH")
	}
	out := &RaydiumCPMMState{
		ProgramID: s.ProgramId, Programdata: s.Programdata, ProgramCodeSHA256: hex.EncodeToString(s.ProgramCodeSha256), DeployedSlot: s.DeployedSlot, TokenProgramCodeSHA256: hex.EncodeToString(s.TokenProgramCodeSha256), Authority: s.Authority, AuthorityBump: s.AuthorityBump, AmmConfig: s.AmmConfig, Vault0: s.Vault0, Vault1: s.Vault1, RawVault0: s.RawVault0, RawVault1: s.RawVault1, ProtocolFeeRate: s.ProtocolFeeRate, FundFeeRate: s.FundFeeRate, CreatorFeeRate: s.CreatorFeeRate, CreatorFeeShareRate: s.CreatorFeeShareRate, CreatorFeeOn: s.CreatorFeeOn, CreatorFeeEnabled: s.CreatorFeeEnabled, ProtocolFees0: s.ProtocolFees0, ProtocolFees1: s.ProtocolFees1, FundFees0: s.FundFees0, FundFees1: s.FundFees1, CreatorFees0: s.CreatorFees0, CreatorFees1: s.CreatorFees1, BankSlot: s.BankSlot, BankUnixTimestamp: s.BankUnixTimestamp, BankEpoch: s.BankEpoch, OpenTime: s.OpenTime, RecentEpoch: s.RecentEpoch, Mint0Decimals: s.Mint0Decimals, Mint1Decimals: s.Mint1Decimals}
	if observation := s.Observation; observation != nil {
		if len(observation.Entries) != raydiumCPMMObservationCount {
			return nil, errors.New("RAYDIUM_OBSERVATION_STATE")
		}
		out.Observation = &RaydiumCPMMObservationState{
			Initialized: observation.Initialized, Index: observation.Index,
			LastUpdateTimestamp: observation.LastUpdateTimestamp,
			Entries:             make([]RaydiumCPMMObservation, 0, len(observation.Entries)),
		}
		for _, entry := range observation.Entries {
			if entry == nil || entry.CumulativeToken_0PriceX32 == nil || entry.CumulativeToken_1PriceX32 == nil {
				return nil, errors.New("RAYDIUM_OBSERVATION_STATE")
			}
			token0, err := AmountFromBytes(entry.CumulativeToken_0PriceX32.Uint256Be)
			if err != nil {
				return nil, err
			}
			token1, err := AmountFromBytes(entry.CumulativeToken_1PriceX32.Uint256Be)
			if err != nil {
				return nil, err
			}
			out.Observation.Entries = append(out.Observation.Entries, RaydiumCPMMObservation{
				BlockTimestamp:           entry.BlockTimestamp,
				CumulativeToken0PriceX32: token0,
				CumulativeToken1PriceX32: token1,
			})
		}
	}
	if e := out.validateWire(); e != nil {
		return nil, e
	}
	return out, nil
}
