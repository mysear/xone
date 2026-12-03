package evm

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"math/big"

	"github.com/ethereum/go-ethereum/common"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

const PancakeV3BSCRuntimeBytes = 22962

type PancakeV3RuntimeIdentity struct {
	Factory, Token0, Token1 string
	Fee                     uint32
	TickSpacing             int32
}

// VerifyPancakeV3BSCRuntime admits the compiler-pinned pool image and its
// immutable values. The template includes the metadata bytes.
func VerifyPancakeV3BSCRuntime(code []byte, identity PancakeV3RuntimeIdentity) (string, error) {
	invalid := errors.New("PANCAKE_V3_RUNTIME_TEMPLATE_MISMATCH")
	if len(code) != PancakeV3BSCRuntimeBytes || identity.Token0 >= identity.Token1 || identity.Fee == 0 || identity.Fee >= 1000000 {
		return "", invalid
	}
	for _, address := range []string{identity.Factory, identity.Token0, identity.Token1} {
		if domain.ValidateEVMAddress(address) != nil || common.HexToAddress(address) == (common.Address{}) {
			return "", invalid
		}
	}
	maximum, err := domain.V3MaxLiquidityPerTick(identity.TickSpacing)
	if err != nil {
		return "", invalid
	}
	// Offsets come from solc's immutableReferences for the retained BSC pool.
	words := []struct {
		value   common.Hash
		offsets []int
	}{
		{common.HexToHash(identity.Factory), []int{8694, 8735, 10453, 10494, 10915, 10960, 11001}},
		{common.HexToHash(identity.Token0), []int{2324, 5186, 7120, 8194, 9074, 16564}},
		{common.HexToHash(identity.Token1), []int{4884, 7169, 8296, 9208, 11277, 16893}},
		{common.BigToHash(new(big.Int).SetUint64(uint64(identity.Fee))), []int{3488, 6983, 7038, 11313, 11776, 11842, 11913, 11984}},
		{common.BigToHash(big.NewInt(int64(identity.TickSpacing))), []int{3249, 11241, 20280, 20330}},
		{common.BigToHash(maximum), []int{8563, 20173, 20228}},
	}
	normalized := bytes.Clone(code)
	for _, word := range words {
		for _, offset := range word.offsets {
			observed := normalized[offset : offset+32]
			if !bytes.Equal(word.value[:], observed) {
				return "", invalid
			}
			clear(observed)
		}
	}
	template := sha256.Sum256(normalized)
	if hex.EncodeToString(template[:]) != config.OfficialPancakeV3BSCRuntimeTemplateSHA256 {
		return "", invalid
	}
	actual := sha256.Sum256(code)
	return hex.EncodeToString(actual[:]), nil
}
