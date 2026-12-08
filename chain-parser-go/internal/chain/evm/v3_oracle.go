package evm

import (
	"context"
	"encoding/binary"
	"errors"
	"fmt"

	"xone/chain-parser-go/internal/domain"
)

func (r v3PoolReader) readSwapOracle(ctx context.Context, slot []byte, bankUnixTimestamp uint64, tickCount int) (*domain.V3OracleState, error) {
	// The pool reader has already checked the ABI width of all Slot0 fields.
	oracle := &domain.V3OracleState{
		BankUnixTimestamp:          bankUnixTimestamp,
		ObservationIndex:           uint32(binary.BigEndian.Uint16(slot[94:96])),
		ObservationCardinality:     uint32(binary.BigEndian.Uint16(slot[126:128])),
		ObservationCardinalityNext: uint32(binary.BigEndian.Uint16(slot[158:160])),
		Ticks:                      make([]domain.V3TickOracle, tickCount),
	}
	if oracle.ObservationIndex >= oracle.ObservationCardinality || oracle.ObservationCardinality > oracle.ObservationCardinalityNext {
		return nil, errors.New("V3_ORACLE_CARDINALITY")
	}
	data := singletonSelector("observations(uint256)") + fmt.Sprintf("%064x", oracle.ObservationIndex)
	_, err := r.callValidated(ctx, data, 4, func(raw []byte) error {
		timestamp, err := wordUint(raw[:32], 32)
		if err != nil || timestamp.Uint64() > bankUnixTimestamp {
			return errors.New("V3_ORACLE_BANK_TIMESTAMP")
		}
		tick, err := wordInt(raw[32:64], 56)
		if err != nil {
			return err
		}
		seconds, err := wordUint(raw[64:96], 160)
		if err != nil {
			return err
		}
		initialized, err := wordUint(raw[96:128], 1)
		if err != nil || initialized.Uint64() != 1 {
			return errors.New("V3_ORACLE_OBSERVATION_UNINITIALIZED")
		}
		oracle.LatestObservation = domain.V3OracleObservation{
			BlockTimestamp:                    uint32(timestamp.Uint64()),
			TickCumulative:                    tick.String(),
			SecondsPerLiquidityCumulativeX128: domain.Amount(seconds.String()),
		}
		return nil
	})
	if err != nil {
		return nil, err
	}
	return oracle, nil
}
