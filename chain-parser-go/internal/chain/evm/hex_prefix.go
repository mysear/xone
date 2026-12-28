package evm

import (
	"encoding/hex"
	"errors"
	"math/big"
)

var errMissingHexPrefix = errors.New("missing 0x prefix")

// decodeNodeHex decodes a JSON-RPC DATA value. The protocol requires the
// lowercase 0x marker, while hex digits remain case-insensitive.
func decodeNodeHex(value string) ([]byte, error) {
	if len(value) < 2 || value[0:2] != "0x" {
		return nil, errMissingHexPrefix
	}
	return hex.DecodeString(value[2:])
}

func parseNodeHexQuantity(value string) (*big.Int, bool) {
	if len(value) < 3 || value[0:2] != "0x" {
		return nil, false
	}
	n, ok := new(big.Int).SetString(value[2:], 16)
	return n, ok
}
