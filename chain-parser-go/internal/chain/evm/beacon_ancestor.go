package evm

import (
	"context"
	"encoding/json"
	"errors"

	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/provenance"
	"xone/chain-parser-go/internal/rpc"
)

type beaconExecutionProofKey struct{}

// WithBeaconExecutionFinality lets native header readers check the signed
// execution head while continuing to verify ancestors by their hash links.
func WithBeaconExecutionFinality(ctx context.Context, proof *provenance.VerifiedExecutionFinality) context.Context {
	return context.WithValue(ctx, beaconExecutionProofKey{}, proof)
}

// BeaconAncestorReader verifies the execution headers linking a finalized head
// to the owner cursor. State and receipt reads still use the normal adapter.
type BeaconAncestorReader struct{ Adapter *Adapter }

func (r BeaconAncestorReader) Header(ctx context.Context, tag string) (domain.BlockRef, error) {
	a := r.Adapter
	if a == nil || a.Client == nil || a.Chain.Key != "evm:1" || a.Chain.BlockIntegrity != ChainNativeCommitmentsV2 || a.Chain.BeaconFinality == nil {
		return domain.BlockRef{}, errors.New("BEACON_ANCESTRY_PROFILE")
	}
	return (TailHeaderReader{Adapter: a}).Header(ctx, tag)
}

// TailHeaderReader binds ancestry using only verified headers for native
// profiles. Complete block reads still verify body, receipts and pool state.
type TailHeaderReader struct{ Adapter *Adapter }

func (r TailHeaderReader) Header(ctx context.Context, tag string) (domain.BlockRef, error) {
	a := r.Adapter
	if a == nil || a.Client == nil {
		return domain.BlockRef{}, errors.New("EVM_TAIL_HEADER_ADAPTER")
	}
	height, err := canonicalIndex(tag)
	if err != nil {
		return domain.BlockRef{}, err
	}
	if a.Chain.BlockIntegrity != ChainNativeCommitmentsV2 {
		return a.Header(ctx, tag)
	}
	var raw json.RawMessage
	var ref domain.BlockRef
	_, err = rpc.CallValidated(ctx, a.Client, "eth_getBlockByNumber", []any{tag, false}, &raw, func(candidate *json.RawMessage) error {
		header, err := VerifyChainHeaderJSON(ctx, a.Chain.Key, *candidate)
		if err != nil {
			return err
		}
		block, err := blockReference(a.Chain.Key, header.Block)
		if err != nil {
			return err
		}
		if block.Number != height {
			return errors.New("BLOCK_INTEGRITY_HEIGHT")
		}
		if err = checkBlockReference(ctx, a.Chain.Key, header.Block); err != nil {
			return err
		}
		ref = block
		return nil
	})
	if err != nil {
		return domain.BlockRef{}, err
	}
	return ref, nil
}
