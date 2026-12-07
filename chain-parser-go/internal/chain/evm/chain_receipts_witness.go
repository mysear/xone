package evm

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"time"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/rpc"
)

var errNativeReceiptWitnessTargetDisagreement = errors.New("RECEIPT_PROVIDER_DISAGREEMENT")

// VerifyNativeReceiptWitnesses independently reacquires native header/body,
// canonical receipts and SAE successor commitments from healthy sources.
// It never reapplies an own-header root to an SAE target. Uncommitted Bor
// observations are not part of the canonical witness digest or voting proof.
func (a *Adapter) VerifyNativeReceiptWitnesses(ctx context.Context, expected VerifiedReceiptCoverage, mode string, limits ReceiptProofLimits) error {
	_, err := a.VerifyNativeReceiptWitnessesUsage(ctx, expected, mode, limits)
	return err
}
func (a *Adapter) VerifyNativeReceiptWitnessesUsage(ctx context.Context, expected VerifiedReceiptCoverage, mode string, limits ReceiptProofLimits) (used int, err error) {
	remaining := limits.MaxBytes
	defer func() { used = limits.MaxBytes - remaining }()
	err = a.verifyNativeReceiptWitnessesBudget(ctx, expected, mode, limits, &remaining)
	return used, err
}
func (a *Adapter) verifyNativeReceiptWitnessesBudget(ctx context.Context, expected VerifiedReceiptCoverage, mode string, limits ReceiptProofLimits, remaining *int) error {
	if err := limits.validate(); err != nil {
		return err
	}
	if a.Client == nil || a.Client.HTTP == nil || a.Client.HTTP.Timeout <= 0 {
		return errors.New("NATIVE_WITNESS_SOURCE_INVALID")
	}
	if expected.ChainKey != a.Chain.Key || !expected.CanonicalBodyProven || !expected.CanonicalReceiptsProven || expected.Evidence == nil {
		return errors.New("NATIVE_WITNESS_EXPECTED_PROOF_REQUIRED")
	}
	configured, providers := a.Client.ProviderClients()
	if configured < 2 {
		return nil
	}
	if len(providers) < 2 {
		return errors.New("RECEIPT_WITNESS_SOURCE_REQUIRED")
	}
	reader, _, err := newNativeProofScope(ctx, a, limits, "")
	if err != nil {
		return witnessFailure("RECEIPT_WITNESS_UNAVAILABLE", "body", 0, expected.Block.Number, err)
	}
	defer reader.cancel()
	ctx = reader.ctx
	// Recheck the expected proof, so callers cannot upgrade serialized flags.
	expected, err = VerifyNativeReceiptEvidence(ctx, a.Chain.Key, expected.Block, *expected.Evidence, limits)
	if err != nil {
		return err
	}
	if expected.ProofBytesUsed > *remaining {
		return errors.New("NATIVE_WITNESS_BUDGET")
	}
	*remaining -= expected.ProofBytesUsed
	if err = VerifyNativeBusinessCoverage(ctx, a.Chain, expected); err != nil {
		return err
	}
	digest, err := receiptDigest(ctx, expected.CanonicalBlock, expected.CanonicalReceipts)
	if err != nil {
		return err
	}
	reader.budget.remaining = *remaining
	defer func() { *remaining = reader.budget.remaining }()
	deadline, _ := ctx.Deadline()
	confirmed := 0
	var unavailable error
	for i, provider := range providers {
		if err = ctx.Err(); err != nil {
			return err
		}
		attempt := ctx
		cancelAttempt := func() {}
		if len(providers) > 2 {
			attempt, cancelAttempt = context.WithTimeout(ctx, time.Until(deadline)/time.Duration(len(providers)-i))
		}
		reader.ctx = rpc.WithTransportFailureScope(attempt, ctx)
		reader.limits.MaxBytes = reader.budget.remaining
		reader.fullBodyDigest = [32]byte{}
		err = reader.bindProvider(provider, nil)
		if err != nil {
			err = witnessFailure("RECEIPT_WITNESS_UNAVAILABLE", "body", i, expected.Block.Number, err)
		} else {
			err = reader.verifyReceiptWitness(a.Chain, expected, digest, mode, i)
		}
		attemptErr := attempt.Err()
		cancelAttempt()
		if err != nil {
			var witnessErr *NativeWitnessError
			if errors.Is(err, ErrPinnedBlockMismatch) && errors.As(err, &witnessErr) &&
				(witnessErr.Phase == "body" || witnessErr.Phase == "receipts" && errors.Is(err, errPinnedSAELookaheadMismatch)) {
				// A provider that first sees another pinned branch cannot
				// witness it. Closing reads still reject changed anchors.
				continue
			}
			cause := err
			if errors.As(err, &witnessErr) {
				cause = witnessErr.cause
			}
			if len(providers) == 2 || ctx.Err() != nil || !nativeWitnessCanFailOver(cause, attemptErr) {
				return err
			}
			unavailable = err
			continue
		}
		confirmed++
	}
	if confirmed < 2 {
		if unavailable != nil {
			return unavailable
		}
		return errors.New("RECEIPT_WITNESS_SOURCE_REQUIRED")
	}
	return nil
}

func nativeWitnessCanFailOver(err, attemptErr error) bool {
	if errors.Is(err, rpc.ErrResponseLimit) {
		return true
	}
	switch rpc.Classify(err) {
	case rpc.Unavailable, rpc.Transient, rpc.RateLimited, rpc.AccessDenied, rpc.BudgetExceeded:
		return true
	case rpc.Deadline:
		return errors.Is(attemptErr, context.DeadlineExceeded)
	default:
		return false
	}
}

// One proof reader owns the endpoint, deadline and remaining byte allowance for
// this witness. Only its own verified body can supply the receipt proof.
func (r *nativeProofReader) verifyReceiptWitness(chain config.Chain, expected VerifiedReceiptCoverage, digest, mode string, index int) error {
	tag := expected.Block.Number
	var observed VerifiedReceiptCoverage
	var err error
	var before int
	var bodyDigest [32]byte
	var canonicalBody RawBlock
	var hashListOnly bool
	if r.chainKey == "evm:137" {
		header, input, readErr := r.fullBlockTag(tag)
		if readErr != nil {
			return witnessFailure("RECEIPT_WITNESS_UNAVAILABLE", "body", index, tag, readErr)
		}
		hashListOnly = input.TransactionsJSON == nil && input.RawTransactions == nil
		// The Bor coverage verifier checks both tries together.
		if _, _, err = r.prepareCanonicalBody(header, &input); err != nil {
			return witnessFailure("RECEIPT_WITNESS_UNAVAILABLE", "body", index, tag, err)
		}
		bodyDigest = r.fullBodyDigest
		before = r.budget.remaining
		observed, err = r.readBorReceiptCoverage(header.Block, input, mode)
		canonicalBody = observed.CanonicalBlock
	} else {
		body, readErr := r.readBlockProof(tag)
		if readErr != nil {
			return witnessFailure("RECEIPT_WITNESS_UNAVAILABLE", "body", index, tag, readErr)
		}
		bodyDigest = body.verifiedRPCBodyDigest
		hashListOnly = body.TransactionEncodingAuthority == nativeRawTransactionAuthority
		canonicalBody = body.CanonicalBlock
		before = r.budget.remaining
		observed, err = r.readReceiptCoverage(body.Block, mode, &body)
	}
	if err != nil {
		return witnessFailure("RECEIPT_WITNESS_INVALID", "receipts", index, tag, err)
	}
	// Bor observations outside the transactions root can still affect business
	// scope. Check eligibility on each witness before comparing canonical digests.
	if err = VerifyNativeBusinessCoverage(r.ctx, chain, observed); err != nil {
		return err
	}
	encoded, err := json.Marshal(observed.Evidence)
	if err != nil {
		return err
	}
	if extra := len(encoded) - (before - r.budget.remaining); extra > 0 {
		if err = r.budget.charge(extra); err != nil {
			return errors.New("NATIVE_WITNESS_BUDGET")
		}
	}
	observedDigest, err := receiptDigest(r.ctx, observed.CanonicalBlock, observed.CanonicalReceipts)
	if err != nil {
		return err
	}
	if !sameReceiptAnchor(expected.CanonicalBlock, observed.CanonicalBlock) || digest != observedDigest || observed.NativeSemanticsID != expected.NativeSemanticsID || observed.ReceiptRoot != expected.ReceiptRoot || observed.WindowStart != expected.WindowStart || observed.WindowEnd != expected.WindowEnd || !sameNativeStateAnchor(expected.StateAnchor, observed.StateAnchor) {
		return errNativeReceiptWitnessTargetDisagreement
	}
	if err = r.checkProviderIdentity(); err != nil {
		return witnessFailure("RECEIPT_WITNESS_UNAVAILABLE", "body_recheck", index, tag, err)
	}
	if err = r.recheckReceiptWitnessAnchor(observed, canonicalBody, bodyDigest, hashListOnly, index); err != nil {
		return err
	}
	if observed.Evidence.SAE != nil {
		if err = r.recheckSettlingHeader(observed.Evidence.SAE.Headers); err != nil {
			return witnessFailure("RECEIPT_WITNESS_UNAVAILABLE", "settlement_recheck", index, tag, err)
		}
	}
	return r.ctx.Err()
}

func (r *nativeProofReader) recheckReceiptWitnessAnchor(observed VerifiedReceiptCoverage, canonicalBody RawBlock, digest [32]byte, hashListOnly bool, index int) error {
	expected := observed.CanonicalBlock
	var after RawBlock
	var err error
	if hashListOnly {
		// This endpoint already supplied the raw transactions whose root was
		// verified. Compare the full ordered list, including Bor observations.
		expected = observed.Block
		header, _, readErr := r.blockHashList(expected.Number)
		after, err = header.Block, readErr
	} else {
		after, err = r.recheckWitnessBody(canonicalBody, digest)
	}
	if err != nil {
		return witnessFailure("RECEIPT_WITNESS_UNAVAILABLE", "body_recheck", index, expected.Number, err)
	}
	if !sameReceiptAnchor(expected, after) {
		return errors.New("RECEIPT_PROVIDER_DISAGREEMENT")
	}
	return nil
}

// Reacquire the numbered body after receipts. Reuse a byte-identical response
// already proved on this endpoint when it contained all signed transaction
// inputs. Proofs that required additional raw reads go through verification again.
func (r *nativeProofReader) recheckWitnessBody(canonical RawBlock, verifiedRPCBodyDigest [32]byte) (RawBlock, error) {
	tag := canonical.Number
	if verifiedRPCBodyDigest == ([32]byte{}) {
		next, err := r.readBlockProof(tag)
		return next.CanonicalBlock, err
	}
	raw, err := r.call("eth_getBlockByNumber", []any{tag, true})
	if errors.Is(err, rpc.ErrResponseLimit) {
		header, body, err := r.blockHashList(tag)
		if err != nil {
			return RawBlock{}, err
		}
		next, err := r.proveBody(header, body)
		return next.CanonicalBlock, err
	}
	if err != nil {
		return RawBlock{}, err
	}
	if sha256.Sum256(raw) == verifiedRPCBodyDigest {
		return canonical, r.ctx.Err()
	}
	header, body, err := r.decodeFullBlock(tag, raw)
	if err != nil {
		return RawBlock{}, err
	}
	next, err := r.proveBody(header, body)
	return next.CanonicalBlock, err
}

func sameNativeStateAnchor(a, b *ExecutionStateAnchor) bool {
	if a == nil || b == nil {
		return a == nil && b == nil
	}
	return *a == *b
}

// NativeWitnessError preserves the established public error code. The owner
// logs only bounded classifications and the ordinal among healthy witnesses.
// Provider URLs and response bodies never enter the diagnostic fields.
type NativeWitnessError struct {
	code         string
	cause        error
	Phase        string
	WitnessIndex int
	HeightTag    string
	Class        rpc.ErrorClass
}

func (e *NativeWitnessError) Error() string { return e.code }
func (e *NativeWitnessError) Unwrap() error { return e.cause }

func witnessFailure(code, phase string, index int, height string, cause error) *NativeWitnessError {
	class := rpc.Classify(cause)
	switch cause.Error() {
	case "RECEIPT_PROOF_BUDGET", "RECEIPT_PROOF_TRANSACTION_BUDGET", "NATIVE_WITNESS_BUDGET", "NATIVE_RUNTIME_PROOF_BUDGET":
		class = rpc.BudgetExceeded
	}
	return &NativeWitnessError{code: code, cause: cause, Phase: phase, WitnessIndex: index, HeightTag: height, Class: class}
}
