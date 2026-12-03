package evm

import (
	"math/big"
	"strings"
	"testing"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/crypto"
	"xone/chain-parser-go/internal/domain"
)

func TestPancakeV3ProofUsesOriginalPoolSlots(t *testing.T) {
	bitmap := new(big.Int).Lsh(big.NewInt(1), 255)
	state := &domain.V3State{
		SqrtPriceX96: "79228162514264337593543950336",
		Tick:         -1,
		Liquidity:    "200",
		FeeProtocol:  3300<<16 | 3300,
		TickWords:    []domain.V3BitmapWord{{WordPos: -1, Bitmap: domain.Amount(bitmap.String())}},
		Ticks:        []domain.V3Tick{{Tick: -1, LiquidityGross: "5", LiquidityNet: "-2"}},
	}
	slots, err := pancakeV3StateLayout.poolSlots(state)
	if err != nil {
		t.Fatal(err)
	}
	var negativeIndex common.Hash
	for i := range negativeIndex {
		negativeIndex[i] = 0xff
	}
	ticksSlot, bitmapSlot := common.HexToHash("0x06"), common.HexToHash("0x07")
	tickKey := crypto.Keccak256Hash(negativeIndex[:], ticksSlot[:])
	bitmapKey := crypto.Keccak256Hash(negativeIndex[:], bitmapSlot[:])
	initializedKey := common.BigToHash(new(big.Int).Add(tickKey.Big(), big.NewInt(3)))
	tickAndPrice := "123456789abcffffff0000000000000001000000000000000000000000"
	tests := []struct {
		name, valid, invalid string
		key                  common.Hash
	}{
		{"price and tick", "0x000000" + tickAndPrice, "0x000001" + tickAndPrice, common.Hash{}},
		{"liquidity", "0xc8", "0xc9", common.HexToHash("0x05")},
		{"fee and lock", "0x010ce40ce4", "0x000ce40ce4", common.HexToHash("0x01")},
		{"LM pointer", "0x0", "0x01", common.HexToHash("0x010008")},
		{"bitmap", "0x" + bitmap.Text(16), "0x01", bitmapKey},
		{"tick liquidity", "0x" + strings.Repeat("ff", 15) + "fe" + strings.Repeat("00", 15) + "05", "0x05", tickKey},
		{"tick initialized", "0x01" + strings.Repeat("00", 30) + "21", "0x21", initializedKey},
	}
	if len(slots) != len(tests) {
		t.Fatalf("got %d slots, want %d", len(slots), len(tests))
	}
	for i, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			got := slots[i]
			if got.key != tc.key || !got.matches(tc.valid) || got.matches(tc.invalid) {
				t.Fatalf("slot %+v does not match the original layout at %s", got, tc.key)
			}
		})
	}
	if slots[2].matches("0x011ce40ce4") {
		t.Fatal("the high half of the protocol fee must match the proven word")
	}
}
