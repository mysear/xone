package evm

import (
	"strings"
	"testing"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/crypto"
	"xone/chain-parser-go/internal/domain"
)

func TestPancakeLmProofUsesEachGenerationStorageLayout(t *testing.T) {
	tick := domain.PancakeLmTick{Tick: -1, LiquidityGross: "5", LiquidityNet: "-2", RewardGrowthOutside: "13"}
	flags := []domain.PancakeBscLmFlag{{Tick: -1, Migrated: true}}
	first := pancakeLmTickSlots([]domain.PancakeLmTick{tick}, nil, 1)
	later := pancakeLmTickSlots([]domain.PancakeLmTick{tick}, flags, 2)
	signedKey := common.FromHex(strings.Repeat("ff", 32))
	firstKey := crypto.Keccak256Hash(signedKey, common.HexToHash("0x01").Bytes())
	laterKey := crypto.Keccak256Hash(signedKey, common.HexToHash("0x02").Bytes())
	flagKey := crypto.Keccak256Hash(signedKey, make([]byte, 32))
	grossAndNet := "0x" + strings.Repeat("ff", 15) + "fe" + strings.Repeat("00", 15) + "05"
	if len(first) != 2 || len(later) != 3 || first[0].key != firstKey || later[0].key != laterKey ||
		!first[0].matches(grossAndNet) || !later[0].matches(grossAndNet) ||
		!first[1].matches("0x0d") || !later[1].matches("0x0d") || later[2].key != flagKey || !later[2].matches("0x01") {
		t.Fatalf("wrong LM tick layout: %v %v", first, later)
	}
	if later[2].matches("0x00") || later[2].matches("0x02") {
		t.Fatal("migration flag accepted another value")
	}
}
