package domain

import (
	"encoding/binary"
	"encoding/hex"
	"errors"
	"math/big"
	"strconv"
	pb "xone/common/protoc/golang/dexpb"
)

func V3ToProto(v *V3State) (*pb.V3State, error) {
	if v == nil {
		return nil, nil
	}
	if e := v.Validate(); e != nil {
		return nil, e
	}
	amount := func(a Amount) *pb.Amount { b, _ := a.Bytes(); return &pb.Amount{Uint256Be: b} }
	code, _ := hex.DecodeString(v.CodeSHA256)
	factoryCode, _ := hex.DecodeString(v.FactoryCodeSHA256)
	implCode, _ := hex.DecodeString(v.ImplementationCodeSHA256)
	out := &pb.V3State{Implementation: v.Implementation, ImplementationCodeSha256: implCode, FactoryCodeSha256: factoryCode, FeeProtocol: v.FeeProtocol, SqrtPriceX96: amount(v.SqrtPriceX96), Tick: v.Tick, Liquidity: amount(v.Liquidity), TickSpacing: v.TickSpacing, Factory: v.Factory, CodeSha256: code, MaxSteps: v.MaxSteps}
	for _, w := range v.TickWords {
		out.TickWords = append(out.TickWords, &pb.V3BitmapWord{WordPos: w.WordPos, Bitmap: amount(w.Bitmap)})
	}
	for _, t := range v.Ticks {
		net, _ := ParseLiquidityNet(t.LiquidityNet)
		if net.Sign() < 0 {
			net.Add(net, new(big.Int).Lsh(big.NewInt(1), 128))
		}
		b := net.FillBytes(make([]byte, 16))
		out.Ticks = append(out.Ticks, &pb.V3Tick{Tick: t.Tick, LiquidityGross: amount(t.LiquidityGross), LiquidityNetI128Be: b})
	}
	if fees := v.SwapFees; fees != nil {
		out.SwapFees = &pb.V3SwapFeeState{
			FeeGrowthGlobal0X128: amount(fees.FeeGrowthGlobal0X128),
			FeeGrowthGlobal1X128: amount(fees.FeeGrowthGlobal1X128),
			ProtocolFees0:        amount(fees.ProtocolFees0),
			ProtocolFees1:        amount(fees.ProtocolFees1),
			Ticks:                make([]*pb.V3TickFeeGrowth, 0, len(fees.Ticks)),
		}
		for _, row := range fees.Ticks {
			out.SwapFees.Ticks = append(out.SwapFees.Ticks, &pb.V3TickFeeGrowth{
				Tick:                  row.Tick,
				FeeGrowthOutside0X128: amount(row.FeeGrowthOutside0X128),
				FeeGrowthOutside1X128: amount(row.FeeGrowthOutside1X128),
			})
		}
	}
	if oracle := v.Oracle; oracle != nil {
		latest := oracle.LatestObservation
		out.Oracle = &pb.V3OracleState{
			BankUnixTimestamp:          oracle.BankUnixTimestamp,
			ObservationIndex:           oracle.ObservationIndex,
			ObservationCardinality:     oracle.ObservationCardinality,
			ObservationCardinalityNext: oracle.ObservationCardinalityNext,
			LatestObservation: &pb.V3OracleObservation{
				BlockTimestamp:                    latest.BlockTimestamp,
				TickCumulative:                    v3OracleSignedWire(latest.TickCumulative),
				SecondsPerLiquidityCumulativeX128: amount(latest.SecondsPerLiquidityCumulativeX128),
			},
			Ticks: make([]*pb.V3TickOracle, 0, len(oracle.Ticks)),
		}
		for _, row := range oracle.Ticks {
			out.Oracle.Ticks = append(out.Oracle.Ticks, &pb.V3TickOracle{
				Tick:                           row.Tick,
				TickCumulativeOutside:          v3OracleSignedWire(row.TickCumulativeOutside),
				SecondsPerLiquidityOutsideX128: amount(row.SecondsPerLiquidityOutsideX128),
				SecondsOutside:                 row.SecondsOutside,
			})
		}
	}
	return out, nil
}
func V3FromProto(v *pb.V3State) (*V3State, error) {
	if v == nil {
		return nil, nil
	}
	if len(v.CodeSha256) != 32 {
		return nil, errors.New("V3_CODE_IDENTITY")
	}
	amount := func(a *pb.Amount) (Amount, error) {
		if a == nil {
			return "", errors.New("V3_AMOUNT_REQUIRED")
		}
		return AmountFromBytes(a.Uint256Be)
	}
	price, e := amount(v.SqrtPriceX96)
	if e != nil {
		return nil, e
	}
	liquidity, e := amount(v.Liquidity)
	if e != nil {
		return nil, e
	}
	if len(v.FactoryCodeSha256) != 0 && len(v.FactoryCodeSha256) != 32 {
		return nil, errors.New("V3_FACTORY_CODE")
	}
	if len(v.ImplementationCodeSha256) != 0 && len(v.ImplementationCodeSha256) != 32 {
		return nil, errors.New("V3_IMPLEMENTATION_IDENTITY")
	}
	out := &V3State{Implementation: v.Implementation, ImplementationCodeSHA256: hex.EncodeToString(v.ImplementationCodeSha256), FactoryCodeSHA256: hex.EncodeToString(v.FactoryCodeSha256), FeeProtocol: v.FeeProtocol, SqrtPriceX96: price, Tick: v.Tick, Liquidity: liquidity, TickSpacing: v.TickSpacing, Factory: v.Factory, CodeSHA256: hex.EncodeToString(v.CodeSha256), MaxSteps: v.MaxSteps, TickWords: []V3BitmapWord{}, Ticks: []V3Tick{}}
	if len(v.TickWords) > 33 || len(v.Ticks) > 4096 {
		return nil, errors.New("V3_STATE_LIMIT")
	}
	for _, w := range v.TickWords {
		if w == nil {
			return nil, errors.New("V3_BITMAP_REQUIRED")
		}
		bitmap, e := amount(w.Bitmap)
		if e != nil {
			return nil, e
		}
		out.TickWords = append(out.TickWords, V3BitmapWord{WordPos: w.WordPos, Bitmap: bitmap})
	}
	for _, t := range v.Ticks {
		if t == nil || len(t.LiquidityNetI128Be) != 16 {
			return nil, errors.New("V3_LIQUIDITY_NET_WIDTH")
		}
		gross, e := amount(t.LiquidityGross)
		if e != nil {
			return nil, e
		}
		net := new(big.Int).SetBytes(t.LiquidityNetI128Be)
		if t.LiquidityNetI128Be[0]&128 != 0 {
			net.Sub(net, new(big.Int).Lsh(big.NewInt(1), 128))
		}
		out.Ticks = append(out.Ticks, V3Tick{Tick: t.Tick, LiquidityGross: gross, LiquidityNet: net.String()})
	}
	if fees := v.SwapFees; fees != nil {
		if len(fees.Ticks) != len(out.Ticks) {
			return nil, errors.New("V3_SWAP_FEE_TICKS")
		}
		out.SwapFees = &V3SwapFeeState{Ticks: make([]V3TickFeeGrowth, 0, len(fees.Ticks))}
		for _, field := range [...]struct {
			wire  *pb.Amount
			value *Amount
		}{
			{fees.FeeGrowthGlobal0X128, &out.SwapFees.FeeGrowthGlobal0X128},
			{fees.FeeGrowthGlobal1X128, &out.SwapFees.FeeGrowthGlobal1X128},
			{fees.ProtocolFees0, &out.SwapFees.ProtocolFees0},
			{fees.ProtocolFees1, &out.SwapFees.ProtocolFees1},
		} {
			*field.value, e = amount(field.wire)
			if e != nil {
				return nil, e
			}
		}
		for _, row := range fees.Ticks {
			if row == nil {
				return nil, errors.New("V3_SWAP_FEE_TICKS")
			}
			outside0, e := amount(row.FeeGrowthOutside0X128)
			if e != nil {
				return nil, e
			}
			outside1, e := amount(row.FeeGrowthOutside1X128)
			if e != nil {
				return nil, e
			}
			out.SwapFees.Ticks = append(out.SwapFees.Ticks, V3TickFeeGrowth{
				Tick:                  row.Tick,
				FeeGrowthOutside0X128: outside0,
				FeeGrowthOutside1X128: outside1,
			})
		}
	}
	if oracle := v.Oracle; oracle != nil {
		latest := oracle.LatestObservation
		if latest == nil {
			return nil, errors.New("V3_ORACLE_OBSERVATION_REQUIRED")
		}
		if len(oracle.Ticks) != len(out.Ticks) {
			return nil, errors.New("V3_ORACLE_TICKS")
		}
		latestTick, err := v3OracleDecodeSignedWire(latest.TickCumulative)
		if err != nil {
			return nil, err
		}
		latestSeconds, err := amount(latest.SecondsPerLiquidityCumulativeX128)
		if err != nil {
			return nil, err
		}
		out.Oracle = &V3OracleState{
			BankUnixTimestamp:          oracle.BankUnixTimestamp,
			ObservationIndex:           oracle.ObservationIndex,
			ObservationCardinality:     oracle.ObservationCardinality,
			ObservationCardinalityNext: oracle.ObservationCardinalityNext,
			LatestObservation: V3OracleObservation{
				BlockTimestamp:                    latest.BlockTimestamp,
				TickCumulative:                    latestTick,
				SecondsPerLiquidityCumulativeX128: latestSeconds,
			},
			Ticks: make([]V3TickOracle, 0, len(oracle.Ticks)),
		}
		for _, row := range oracle.Ticks {
			if row == nil {
				return nil, errors.New("V3_ORACLE_TICKS")
			}
			tick, err := v3OracleDecodeSignedWire(row.TickCumulativeOutside)
			if err != nil {
				return nil, err
			}
			seconds, err := amount(row.SecondsPerLiquidityOutsideX128)
			if err != nil {
				return nil, err
			}
			out.Oracle.Ticks = append(out.Oracle.Ticks, V3TickOracle{
				Tick:                           row.Tick,
				TickCumulativeOutside:          tick,
				SecondsPerLiquidityOutsideX128: seconds,
				SecondsOutside:                 row.SecondsOutside,
			})
		}
	}
	return out, out.Validate()
}

func v3OracleSignedWire(value string) []byte {
	n, _ := ParseV3OracleCumulative(value)
	var word [8]byte
	binary.BigEndian.PutUint64(word[:], uint64(n))
	return word[1:]
}

func v3OracleDecodeSignedWire(raw []byte) (string, error) {
	if len(raw) != 7 {
		return "", errors.New("V3_ORACLE_SIGNED_WIDTH")
	}
	var word [8]byte
	copy(word[:7], raw)
	n := int64(binary.BigEndian.Uint64(word[:])) >> 8
	return strconv.FormatInt(n, 10), nil
}
