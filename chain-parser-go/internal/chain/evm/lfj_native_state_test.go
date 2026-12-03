package evm

import (
	"encoding/binary"
	"testing"

	"github.com/ethereum/go-ethereum/common"
)

func TestLfjFactoryProofChecksPackedRegistryAndRoutingFlag(t *testing.T) {
	token0 := "0x0000000000000000000000000000000000000001"
	token1 := "0x0000000000000000000000000000000000000002"
	pool := "0x0000000000000000000000000000000000000003"
	key := lfjRegistryKey(token0, token1, 20)
	if key != lfjRegistryKey(token1, token0, 20) || key == lfjRegistryKey(token0, token1, 25) {
		t.Fatal("registry key did not bind sorted tokens and bin step")
	}
	var word common.Hash
	copy(word[10:30], common.FromHex(pool))
	binary.BigEndian.PutUint16(word[30:], 20)
	for _, owner := range []byte{0, 1} {
		word[9] = owner
		if !lfjRegistryMatches(word, pool, 20) || lfjRegistryMatches(word, token1, 20) || lfjRegistryMatches(word, pool, 25) {
			t.Fatal("registry proof did not bind pool identity")
		}
	}
	word[8] = 1
	if lfjRegistryMatches(word, pool, 20) {
		t.Fatal("factory excluded the pool from routing")
	}
}
