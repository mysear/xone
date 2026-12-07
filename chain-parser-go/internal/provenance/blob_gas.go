package provenance

import (
	"errors"
	"math/big"
	"math/bits"

	"github.com/ethereum/go-ethereum/consensus/misc/eip4844"
	"github.com/ethereum/go-ethereum/core/types"
	"github.com/ethereum/go-ethereum/params"
)

func VerifyMainnetBlobGasHeader(header *types.Header) error {
	config := params.MainnetChainConfig
	if !config.IsCancun(header.Number, header.Time) {
		if header.BlobGasUsed != nil || header.ExcessBlobGas != nil || header.ParentBeaconRoot != nil {
			return errors.New("BLOCK_INTEGRITY_BLOB_GAS_BEFORE_CANCUN")
		}
		return nil
	}
	if header.BlobGasUsed == nil || header.ExcessBlobGas == nil || header.ParentBeaconRoot == nil ||
		*header.BlobGasUsed > eip4844.MaxBlobGasPerBlock(config, header.Time) ||
		*header.BlobGasUsed%params.BlobTxBlobGasPerBlob != 0 {
		return errors.New("BLOCK_INTEGRITY_BLOB_GAS_HEADER")
	}
	return nil
}

// VerifyMainnetBlobGasTransition checks the excess accumulator for an already
// authenticated adjacent parent and child.
func VerifyMainnetBlobGasTransition(parent, child *types.Header) error {
	config := params.MainnetChainConfig
	if !config.IsCancun(child.Number, child.Time) {
		return nil
	}
	schedule := mainnetBlobSchedule(child.Time)
	if schedule == nil || child.ExcessBlobGas == nil {
		return errors.New("BLOCK_INTEGRITY_BLOB_GAS_HEADER")
	}
	var previousExcess, previousUsed uint64
	if parent.ExcessBlobGas != nil && parent.BlobGasUsed != nil {
		previousExcess, previousUsed = *parent.ExcessBlobGas, *parent.BlobGasUsed
	}
	total, carry := bits.Add64(previousExcess, previousUsed, 0)
	if carry != 0 {
		return errors.New("BLOCK_INTEGRITY_BLOB_GAS_OVERFLOW")
	}
	target := uint64(schedule.Target) * params.BlobTxBlobGasPerBlob
	var expected uint64
	if total >= target {
		expected = total - target
		if config.IsOsaka(child.Number, child.Time) && blobPriceBelowReserve(previousExcess, schedule.UpdateFraction, parent.BaseFee) {
			expected = previousExcess + previousUsed*uint64(schedule.Max-schedule.Target)/uint64(schedule.Max)
		}
	}
	if *child.ExcessBlobGas != expected {
		return errors.New("BLOCK_INTEGRITY_EXCESS_BLOB_GAS")
	}
	return nil
}

func mainnetBlobSchedule(timestamp uint64) *params.BlobConfig {
	config := params.MainnetChainConfig
	london, schedule := config.LondonBlock, config.BlobScheduleConfig
	switch {
	case config.IsBPO5(london, timestamp) && schedule.BPO5 != nil:
		return schedule.BPO5
	case config.IsBPO4(london, timestamp) && schedule.BPO4 != nil:
		return schedule.BPO4
	case config.IsBPO3(london, timestamp) && schedule.BPO3 != nil:
		return schedule.BPO3
	case config.IsBPO2(london, timestamp) && schedule.BPO2 != nil:
		return schedule.BPO2
	case config.IsBPO1(london, timestamp) && schedule.BPO1 != nil:
		return schedule.BPO1
	case config.IsOsaka(london, timestamp) && schedule.Osaka != nil:
		return schedule.Osaka
	case config.IsPrague(london, timestamp) && schedule.Prague != nil:
		return schedule.Prague
	default:
		return schedule.Cancun
	}
}

func blobPriceBelowReserve(excess, updateFraction uint64, parentBaseFee *big.Int) bool {
	// Compare the integer result of the EIP-4844 series to the rounded-up
	// reserve, stopping as soon as further positive terms cannot change it.
	reserve := new(big.Int).Mul(parentBaseFee, big.NewInt(params.BlobBaseCost))
	unit := new(big.Int).SetUint64(params.BlobTxBlobGasPerBlob)
	reserve.Add(reserve, new(big.Int).Sub(unit, big.NewInt(1))).Quo(reserve, unit)
	denominator := new(big.Int).SetUint64(updateFraction)
	threshold := reserve.Mul(reserve, denominator)
	numerator := new(big.Int).SetUint64(excess)
	term := new(big.Int).Mul(big.NewInt(params.BlobTxMinBlobGasprice), denominator)
	sum, divisor := new(big.Int), new(big.Int)
	for i := uint64(1); term.Sign() > 0; i++ {
		if sum.Add(sum, term).Cmp(threshold) >= 0 {
			return false
		}
		term.Mul(term, numerator).Quo(term, denominator).Quo(term, divisor.SetUint64(i))
	}
	return sum.Cmp(threshold) < 0
}

func VerifyMainnetBlobGasUsed(expected *uint64, actual uint64) error {
	if expected == nil && actual != 0 || expected != nil && *expected != actual {
		return errors.New("BLOCK_INTEGRITY_BLOB_GAS_BODY")
	}
	return nil
}

// verifyMainnetRawBlobGas checks the blob envelopes in an ordered execution
// body whose transaction hashes and trie root have already been verified.
func verifyMainnetRawBlobGas(expected *uint64, transactions [][]byte) error {
	var used uint64
	for _, payload := range transactions {
		if len(payload) == 0 || payload[0] != types.BlobTxType {
			continue
		}
		var tx types.Transaction
		if err := tx.UnmarshalBinary(payload); err != nil || tx.BlobTxSidecar() != nil {
			return errors.New("BLOCK_INTEGRITY_BLOB_TRANSACTION_ENCODING")
		}
		used += tx.BlobGas()
	}
	return VerifyMainnetBlobGasUsed(expected, used)
}
