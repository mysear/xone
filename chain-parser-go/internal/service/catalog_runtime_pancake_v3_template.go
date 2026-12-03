package service

import (
	"encoding/hex"
	"strings"

	"xone/chain-parser-go/internal/chain/evm"
)

const pancakeV3BSCRuntimeBytes = evm.PancakeV3BSCRuntimeBytes
const pancakeV3BSCCompilerInputSHA256 = "f34949d869563816eea3e0fc6396982d879da75d705cf763b26e2302d14bbc1a"
const pancakeV3BSCPoolSourceSHA256 = "93659d5819629b6395b4c0b149bf63f707efcb6e1d7e1a363ffebd9a554d20d1"

func verifyPancakeV3BSCRuntime(observed string, bindings v3PoolImmutables) (string, error) {
	if !strings.HasPrefix(observed, "0x") || len(observed) != 2+2*pancakeV3BSCRuntimeBytes {
		return "", errV3Template
	}
	code, err := hex.DecodeString(observed[2:])
	if err != nil {
		return "", errV3Template
	}
	digest, err := evm.VerifyPancakeV3BSCRuntime(code, evm.PancakeV3RuntimeIdentity{
		Factory: bindings.Factory, Token0: bindings.Token0, Token1: bindings.Token1,
		Fee: bindings.Fee, TickSpacing: bindings.TickSpacing,
	})
	if err != nil {
		return "", errV3Template
	}
	return digest, nil
}
