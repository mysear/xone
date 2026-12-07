package evm

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"

	"github.com/ethereum/go-ethereum/consensus/misc/eip1559"
	"github.com/ethereum/go-ethereum/core/types"
	"github.com/ethereum/go-ethereum/params"

	"xone/chain-parser-go/internal/provenance"
)

func (header ChainHeaderCommitment) needsEthereumFeeParent() bool {
	return header.ethFeeHeader != nil &&
		params.MainnetChainConfig.IsLondon(header.ethFeeHeader.Number)
}

func verifyEthereumFeeParent(ctx context.Context, child ChainHeaderCommitment, raw json.RawMessage) error {
	if !child.needsEthereumFeeParent() {
		return errors.New("ETH_HEADER_FEE_PARENT_UNEXPECTED")
	}
	parent, err := VerifyChainHeaderJSON(ctx, "evm:1", raw)
	if err != nil {
		return err
	}
	if err = checkBlockReference(ctx, "evm:1", parent.Block); err != nil {
		return err
	}
	return verifyEthereumParentBaseFee(parent.ethFeeHeader, child.ethFeeHeader)
}

func verifyEthereumParentBaseFee(parent, child *types.Header) error {
	if parent.Number.Uint64() >= child.Number.Uint64() ||
		child.Number.Uint64()-parent.Number.Uint64() != 1 ||
		child.ParentHash != parent.Hash() || child.Time <= parent.Time {
		return errors.New("ETH_HEADER_FEE_PARENT_IDENTITY")
	}
	config := params.MainnetChainConfig
	if !config.IsLondon(parent.Number) && parent.GasLimit > params.MaxGasLimit/config.ElasticityMultiplier() {
		return errors.New("ETH_HEADER_FEE_GAS_LIMIT")
	}
	for _, header := range []*types.Header{parent, child} {
		if header.GasLimit < params.MinGasLimit || header.GasLimit > params.MaxGasLimit ||
			header.GasUsed > header.GasLimit {
			return errors.New("ETH_HEADER_FEE_GAS_LIMIT")
		}
		if config.IsLondon(header.Number) {
			if header.BaseFee == nil || header.BaseFee.Sign() < 0 || header.BaseFee.BitLen() > 256 {
				return errors.New("ETH_HEADER_BASE_FEE_ENCODING")
			}
		} else if header.BaseFee != nil {
			return errors.New("ETH_HEADER_BASE_FEE_BEFORE_LONDON")
		}
	}
	if err := eip1559.VerifyEIP1559Header(config, parent, child); err != nil {
		return fmt.Errorf("ETH_HEADER_FEE_TRANSITION: %w", err)
	}
	return provenance.VerifyMainnetBlobGasTransition(parent, child)
}
