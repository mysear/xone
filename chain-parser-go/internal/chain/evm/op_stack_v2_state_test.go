package evm

import (
	"testing"

	"github.com/ethereum/go-ethereum/common"
)

func TestOPStackV2FactoryFeeOverrides(t *testing.T) {
	for _, tc := range []struct {
		name       string
		base, pool common.Hash
		want       uint64
		reject     bool
	}{
		{name: "use default", base: evmSlotWord(30), want: 30},
		{name: "override", base: evmSlotWord(30), pool: evmSlotWord(100), want: 100},
		{name: "explicitly free", base: evmSlotWord(30), pool: evmSlotWord(420)},
		{name: "invalid default", base: evmSlotWord(420), reject: true},
		{name: "invalid override", base: evmSlotWord(30), pool: evmSlotWord(301), reject: true},
		{name: "out of range high bits", base: evmSlotWord(30), pool: common.Hash{0: 1, 31: 20}, reject: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			got, err := opStackV2EffectiveFee(tc.base, tc.pool)
			if (err != nil) != tc.reject || got != tc.want {
				t.Fatalf("got fee %d and error %v, want fee %d and reject %t", got, err, tc.want, tc.reject)
			}
		})
	}
}
