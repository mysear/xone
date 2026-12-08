package domain

import (
	"errors"
	"strconv"
)

type V3OracleObservation struct {
	BlockTimestamp                    uint32 `json:"block_timestamp"`
	TickCumulative                    string `json:"tick_cumulative"`
	SecondsPerLiquidityCumulativeX128 Amount `json:"seconds_per_liquidity_cumulative_x128"`
}

type V3TickOracle struct {
	Tick                           int32  `json:"tick"`
	TickCumulativeOutside          string `json:"tick_cumulative_outside"`
	SecondsPerLiquidityOutsideX128 Amount `json:"seconds_per_liquidity_outside_x128"`
	SecondsOutside                 uint32 `json:"seconds_outside"`
}

type V3OracleState struct {
	BankUnixTimestamp          uint64              `json:"bank_unix_timestamp"`
	ObservationIndex           uint32              `json:"observation_index"`
	ObservationCardinality     uint32              `json:"observation_cardinality"`
	ObservationCardinalityNext uint32              `json:"observation_cardinality_next"`
	LatestObservation          V3OracleObservation `json:"latest_observation"`
	Ticks                      []V3TickOracle      `json:"ticks"`
}

func ParseV3OracleCumulative(value string) (int64, error) {
	n, err := strconv.ParseInt(value, 10, 56)
	if err != nil || strconv.FormatInt(n, 10) != value {
		return 0, errors.New("V3_ORACLE_SIGNED56")
	}
	return n, nil
}

func (o V3OracleState) validate(ticks []V3Tick) error {
	if o.ObservationIndex >= o.ObservationCardinality || o.ObservationCardinality > o.ObservationCardinalityNext || o.ObservationCardinalityNext > 65535 {
		return errors.New("V3_ORACLE_CARDINALITY")
	}
	latest := o.LatestObservation
	if o.BankUnixTimestamp > ^uint64(0)/1000 || uint64(latest.BlockTimestamp) > o.BankUnixTimestamp {
		return errors.New("V3_ORACLE_BANK_TIMESTAMP")
	}
	if err := validateV3OracleAccumulators(latest.TickCumulative, latest.SecondsPerLiquidityCumulativeX128); err != nil {
		return err
	}
	if len(o.Ticks) != len(ticks) {
		return errors.New("V3_ORACLE_TICKS")
	}
	for i, row := range o.Ticks {
		if row.Tick != ticks[i].Tick {
			return errors.New("V3_ORACLE_TICKS")
		}
		if err := validateV3OracleAccumulators(row.TickCumulativeOutside, row.SecondsPerLiquidityOutsideX128); err != nil {
			return err
		}
	}
	return nil
}

func validateV3OracleAccumulators(tick string, seconds Amount) error {
	if _, err := ParseV3OracleCumulative(tick); err != nil {
		return err
	}
	value, err := ParseAmount(string(seconds))
	if err != nil || value.Big().BitLen() > 160 {
		return errors.New("V3_ORACLE_SECONDS_PER_LIQUIDITY")
	}
	return nil
}
