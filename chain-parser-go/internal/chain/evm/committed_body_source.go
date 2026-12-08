package evm

import (
	"context"
	"encoding/hex"
	"errors"
	"fmt"
	"strings"

	"xone/chain-parser-go/internal/domain"
)

const fullBodyCoverage = "all-header-body-transactions"
const borBodyCoverage = "canonical-header-transactions/system-observations-isolated"

// NativeRPCBodySource refers only to the endpoint of the final native body
// recheck. It does not attribute receipt, state, or other provider reads.
type NativeRPCBodySource struct {
	ProviderID        string `json:"provider_id"`
	ProviderSHA256    string `json:"provider_sha256"`
	RPCBodySHA256     string `json:"rpc_body_sha256"`
	BodyCoverageScope string `json:"body_coverage_scope"`
}

func nativeSourceDigest(value string) bool {
	raw, err := hex.DecodeString(value)
	return err == nil && len(raw) == 32 && hex.EncodeToString(raw) == value && value != strings.Repeat("0", 64)
}

func (s NativeRPCBodySource) Validate() error {
	if !nativeSourceDigest(s.ProviderSHA256) || !nativeSourceDigest(s.RPCBodySHA256) ||
		s.ProviderID != "rpc-"+s.ProviderSHA256[:24] ||
		(s.BodyCoverageScope != fullBodyCoverage && s.BodyCoverageScope != borBodyCoverage) {
		return errors.New("EVM_BODY_SOURCE_IDENTITY")
	}
	return nil
}

type nativeBodySourceSinkKey struct{}
type nativeBodySourceSink func(domain.BlockRef, NativeRPCBodySource)

// WithNativeRPCBodySource limits the notification to this state read. Failed
// reads and block proofs requiring separate raw transactions notify no sink.
func WithNativeRPCBodySource(ctx context.Context, sink func(domain.BlockRef, NativeRPCBodySource)) context.Context {
	return context.WithValue(ctx, nativeBodySourceSinkKey{}, nativeBodySourceSink(sink))
}

func recordNativeRPCBodySource(ctx context.Context, ref domain.BlockRef, proof *ChainBlockBodyProof) {
	sink, _ := ctx.Value(nativeBodySourceSinkKey{}).(nativeBodySourceSink)
	if sink == nil || proof == nil || proof.verifiedRPCBodyDigest == ([32]byte{}) || proof.bodyProvider == ([32]byte{}) {
		return
	}
	source := NativeRPCBodySource{
		ProviderID:        "rpc-" + hex.EncodeToString(proof.bodyProvider[:12]),
		ProviderSHA256:    hex.EncodeToString(proof.bodyProvider[:]),
		RPCBodySHA256:     hex.EncodeToString(proof.verifiedRPCBodyDigest[:]),
		BodyCoverageScope: proof.BodyCoverageScope,
	}
	if source.Validate() == nil {
		sink(ref, source)
	}
}

// VerifyNativeRPCBodySource replays a literal eth_getBlockByNumber(..., true)
// result without networking or auxiliary signed-transaction inputs.
func VerifyNativeRPCBodySource(ctx context.Context, raw []byte, ref domain.BlockRef) (string, error) {
	if _, err := knownBodyGenesis(ref.ChainKey); err != nil {
		return "", err
	}
	const maxBytes = 64 << 20 // Normal native proof budget ceiling.
	reader := nativeProofReader{
		ctx: ctx, chainKey: ref.ChainKey,
		limits: ReceiptProofLimits{MaxTransactions: 100000},
		budget: receiptProofBudget{remaining: maxBytes},
	}
	header, body, err := reader.decodeFullBlock(fmt.Sprintf("0x%x", ref.Number), raw)
	if err != nil {
		return "", err
	}
	proof, err := reader.proveBody(header, body)
	if err != nil {
		return "", err
	}
	actual, err := blockReference(ref.ChainKey, proof.Block)
	if err != nil || actual != ref {
		return "", errors.New("EVM_BODY_SOURCE_BLOCK_MISMATCH")
	}
	return proof.BodyCoverageScope, ctx.Err()
}
