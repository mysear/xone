package rpc

import "math/big"

func parseNodeHexQuantity(value string) (*big.Int, bool) {
	if len(value) < 3 || value[0:2] != "0x" {
		return nil, false
	}
	return new(big.Int).SetString(value[2:], 16)
}
