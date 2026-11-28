package service

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"strings"

	"xone/chain-parser-go/internal/config"
)

const pancakeV3BSCRuntimeBytes = 22962
const pancakeV3BSCCompilerInputSHA256 = "f34949d869563816eea3e0fc6396982d879da75d705cf763b26e2302d14bbc1a"
const pancakeV3BSCPoolSourceSHA256 = "93659d5819629b6395b4c0b149bf63f707efcb6e1d7e1a363ffebd9a554d20d1"

// Offsets come from solc's immutableReferences for the retained BSC pool
// source. The normalized digest includes the metadata bytes.
var pancakeV3BSCImmutables = []struct {
	name    string
	offsets []int
}{
	{"factory", []int{8694, 8735, 10453, 10494, 10915, 10960, 11001}},
	{"token0", []int{2324, 5186, 7120, 8194, 9074, 16564}},
	{"token1", []int{4884, 7169, 8296, 9208, 11277, 16893}},
	{"fee", []int{3488, 6983, 7038, 11313, 11776, 11842, 11913, 11984}},
	{"tickSpacing", []int{3249, 11241, 20280, 20330}},
	{"maxLiquidityPerTick", []int{8563, 20173, 20228}},
}

func verifyPancakeV3BSCRuntime(observed string, bindings v3PoolImmutables) (string, error) {
	if !strings.HasPrefix(observed, "0x") || len(observed) != 2+2*pancakeV3BSCRuntimeBytes {
		return "", errV3Template
	}
	code, err := hex.DecodeString(observed[2:])
	if err != nil {
		return "", errV3Template
	}
	actual := sha256.Sum256(code)
	for _, immutable := range pancakeV3BSCImmutables {
		word, err := bindings.word(immutable.name)
		if err != nil {
			return "", err
		}
		for _, offset := range immutable.offsets {
			observedWord := code[offset : offset+32]
			if !bytes.Equal(word, observedWord) {
				return "", errV3Template
			}
			clear(observedWord)
		}
	}
	normalized := sha256.Sum256(code)
	if hex.EncodeToString(normalized[:]) != config.OfficialPancakeV3BSCRuntimeTemplateSHA256 {
		return "", errV3Template
	}
	return hex.EncodeToString(actual[:]), nil
}
