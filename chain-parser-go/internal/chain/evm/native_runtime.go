package evm

import (
	"context"
	"encoding/json"
	"errors"
	"strings"
	"sync"

	"xone/chain-parser-go/internal/config"
)

var errNativeAnchorReorged = errors.New("ANCHOR_REORGED")
var errNativeSettlingAnchorChanged = errors.New("SAE_SETTLING_ANCHOR_CHANGED")

type nativeReadSession struct {
	mu        sync.Mutex
	ctx       context.Context
	limits    ReceiptProofLimits
	remaining int
	rejected  bool
}

// NativeRuntimeLimits is shared by normal, factory and history readers. The
// optional config section belongs to config, not the chain codec package.
func NativeRuntimeLimits(chain config.Chain) (ReceiptProofLimits, error) {
	var limits ReceiptProofLimits
	if chain.NativeProof == nil {
		return limits, errors.New("NATIVE_PROOF_CONFIG_REQUIRED")
	}
	p := chain.NativeProof
	limits = ReceiptProofLimits{
		MaxBytes: p.MaxBytes, MaxHeaders: p.MaxHeaders,
		MaxWindowBlocks: p.MaxWindowBlocks, MaxTransactions: p.MaxTransactions,
		MaxLookahead: p.MaxLookahead,
	}
	return limits, limits.validate()
}
func (s *nativeReadSession) available() (ReceiptProofLimits, error) {
	l := s.limits
	if s.rejected {
		return l, errors.New("NATIVE_RUNTIME_SESSION_REJECTED")
	}
	l.MaxBytes = s.remaining
	if l.MaxBytes <= 0 {
		return l, errors.New("NATIVE_RUNTIME_PROOF_BUDGET")
	}
	return l, nil
}
func (s *nativeReadSession) consume(bytes int) error {
	if s.rejected {
		return errors.New("NATIVE_RUNTIME_SESSION_REJECTED")
	}
	if bytes < 0 || bytes > s.remaining {
		return errors.New("NATIVE_RUNTIME_PROOF_BUDGET")
	}
	s.remaining -= bytes
	return nil
}

// Caller holds mu. Releasing unknown remaining allowance after a rejected
// proof makes the session terminal, without reporting a fabricated byte overrun.
func (s *nativeReadSession) reject() {
	if s.remaining > 0 {
		s.rejected = true
	}
	s.remaining = 0
}

// Caller holds mu. A failed proof may already have consumed wire or verifier
// work that its reader cannot return as a complete usage record.
func (s *nativeReadSession) rejectOnError(err *error) {
	if *err != nil {
		s.reject()
	}
}

func (a *Adapter) nativeRuntimeBlock(ctx context.Context, tag string) (RawBlock, error) {
	var empty RawBlock
	limits, err := NativeRuntimeLimits(a.Chain)
	if err != nil {
		return empty, err
	}
	session := &nativeReadSession{ctx: ctx, limits: limits, remaining: limits.MaxBytes}
	var proof ChainBlockBodyProof
	if strings.HasPrefix(tag, "0x") {
		proof, err = a.ReadNativeBlockProof(ctx, tag, limits)
	} else {
		proof, err = a.ReadNativeSettledBlockProof(ctx, tag, limits)
	}
	if err != nil {
		return empty, err
	}
	if err = session.consume(proof.ProofBytesUsed); err != nil {
		return empty, err
	}
	block := proof.Block
	block.NativeBodyProof = &proof
	block.ObservedHead = proof.ObservedHead
	block.nativeSession = session
	block.nativeContext = ctx
	return block, nil
}

// ReadQualifiedReceipts is the normal entry point. V2 always carries typed
// coverage and archive evidence; it never falls through to own-header roots or
// legacy witnesses after a successor/system-isolation proof has succeeded.
func (a *Adapter) ReadQualifiedReceipts(ctx context.Context, block RawBlock, requireState bool) (RawBlock, []Receipt, error) {
	return a.readQualifiedReceipts(ctx, block, requireState, nil)
}

func (p *ChainBlockBodyProof) withObservedSettlement(ctx context.Context) context.Context {
	for _, ref := range p.observedSettlement {
		ctx = WithPinnedBlockReference(ctx, ref)
	}
	return ctx
}

func (a *Adapter) readQualifiedReceipts(ctx context.Context, block RawBlock, requireState bool, archived *NativeReceiptEvidence) (_ RawBlock, _ []Receipt, err error) {
	if a.Chain.BlockIntegrity != ChainNativeCommitmentsV2 {
		receipts, err := a.ReadReceiptsWithMode(ctx, block, a.Chain.ReceiptsMode)
		if err != nil {
			return block, nil, err
		}
		if err = a.verifyReceiptWitnesses(ctx, block, receipts); err != nil {
			return block, nil, err
		}
		if err = verifyReceiptPoolTransitions(ctx, a.Chain, receipts); err != nil {
			return block, nil, err
		}
		return block, receipts, nil
	}
	if block.NativeBodyProof == nil || block.nativeSession == nil || block.nativeSession.ctx != ctx {
		return block, nil, errors.New("NATIVE_NORMAL_BODY_PROOF_REQUIRED")
	}
	session := block.nativeSession
	session.mu.Lock()
	defer session.mu.Unlock()
	limits, err := session.available()
	if err != nil {
		return block, nil, err
	}
	defer session.rejectOnError(&err)
	proofCtx := block.NativeBodyProof.withObservedSettlement(ctx)
	var coverage VerifiedReceiptCoverage
	if archived != nil {
		coverage, err = verifyHistoryArchiveReceipts(proofCtx, a.Chain.Key, block, *archived, limits)
	} else {
		coverage, err = a.readNativeReceiptCoverageCached(proofCtx, block, a.Chain.ReceiptsMode, limits, block.NativeBodyProof)
	}
	if err != nil {
		return block, nil, err
	}
	if err = session.consume(coverage.ProofBytesUsed); err != nil {
		return block, nil, err
	}
	if err = VerifyNativeBusinessCoverage(proofCtx, a.Chain, coverage); err != nil {
		return block, nil, err
	}
	limits, err = session.available()
	if err != nil {
		return block, nil, err
	}
	witnessBytes, err := a.VerifyNativeReceiptWitnessesUsage(proofCtx, coverage, a.Chain.ReceiptsMode, limits)
	if err != nil {
		return block, nil, err
	}
	if err = session.consume(witnessBytes); err != nil {
		return block, nil, err
	}
	state, stateErr := coverage.TargetStateAnchor()
	if stateErr != nil && requireState {
		return block, nil, stateErr
	}
	if err = ctx.Err(); err != nil {
		return block, nil, err
	}
	block.NativeCoverage = &coverage
	block.CurrentStateAnchor = state
	block.nativeContext = ctx
	return block, coverage.CanonicalReceipts, nil
}
func nativeBusinessAddresses(chain config.Chain, block RawBlock) []string {
	seen := map[string]bool{}
	add := func(address string) {
		if receiptHex(address, 20) {
			seen[strings.ToLower(address)] = true
		}
	}
	for _, pool := range chain.Pools {
		add(pool.ID)
		if pool.Weighted != nil {
			add(pool.Weighted.ExpectedVault)
		}
		if pool.Stable != nil {
			add(pool.Stable.ExpectedVault)
			add(pool.Stable.ExpectedFactory)
		}
		if pool.SingletonCL != nil {
			add(pool.SingletonCL.Manager)
		}
		if pool.SingletonAdvanced != nil {
			add(pool.SingletonAdvanced.Manager)
		}
		if pool.V2 != nil {
			add(pool.V2.ExpectedFactory)
		}
		if pool.V3 != nil {
			add(pool.V3.ExpectedFactory)
		}
	}
	height, _ := canonicalIndex(block.Number)
	if chain.DynamicCatalog != nil {
		for _, source := range chain.DynamicCatalog.Sources {
			if height >= source.Since && (source.Until == 0 || height <= source.Until) {
				add(source.Address)
			}
		}
	}
	out := make([]string, 0, len(seen))
	for address := range seen {
		out = append(out, address)
	}
	return out
}
func (a *Adapter) recheckBlock(ctx context.Context, block RawBlock) (_ RawBlock, err error) {
	if a.Chain.BlockIntegrity != ChainNativeCommitmentsV2 {
		// State and historical block references have a representable clock.
		// Receipt-only callers can also recheck their raw timestamp unchanged.
		_, timestampErr := checkedEVMTimestampMS(block.Timestamp)
		return a.readBlock(ctx, block.Number, timestampErr == nil)
	}
	if block.NativeBodyProof == nil || block.nativeSession == nil || block.nativeSession.ctx != ctx {
		return RawBlock{}, errors.New("NATIVE_NORMAL_BODY_PROOF_REQUIRED")
	}
	session := block.nativeSession
	session.mu.Lock()
	defer session.mu.Unlock()
	limits, err := session.available()
	if err != nil {
		return RawBlock{}, err
	}
	defer session.rejectOnError(&err)
	ctx = block.NativeBodyProof.withObservedSettlement(ctx)
	var observed RawBlock
	var used int
	if block.NativeBodyProof.TransactionEncodingAuthority == nativeRawTransactionAuthority {
		// The opening proof already verified these signed transactions. A
		// fresh hash-verified header and identical ordered hashes establish
		// that the same body is still canonical, including any Bor suffix.
		observed, used, err = readNativeProofWithBudget(ctx, a, limits, nil, func(r *nativeProofReader) (RawBlock, error) {
			header, _, err := r.blockHashList(block.Number)
			return header.Block, err
		})
	} else {
		var proof ChainBlockBodyProof
		proof, err = a.ReadNativeBlockProof(ctx, block.Number, limits)
		observed, used = proof.Block, proof.ProofBytesUsed
		if err == nil {
			// Retain the local source token only for the canonical recheck
			// actually accepted below, never for the opening state reader.
			observed.NativeBodyProof = &proof
		}
	}
	if err != nil {
		return RawBlock{}, err
	}
	if err = session.consume(used); err != nil {
		return RawBlock{}, err
	}
	if !sameReceiptAnchor(block, observed) {
		return RawBlock{}, errNativeAnchorReorged
	}
	// Only SAE has successor work after the final body proof. Own-header
	// completion may use the last byte without requiring a budget for a no-op.
	if block.NativeCoverage != nil && block.NativeCoverage.Evidence != nil && block.NativeCoverage.Evidence.SAE != nil {
		limits, err = session.available()
		if err != nil {
			return RawBlock{}, err
		}
		used, err := a.recheckNativeSettling(ctx, *block.NativeCoverage, limits)
		if err != nil {
			return RawBlock{}, err
		}
		if err = session.consume(used); err != nil {
			return RawBlock{}, err
		}
	}
	return observed, ctx.Err()
}
func (b RawBlock) NativeReadContext() context.Context { return b.nativeContext }

// VerifyNativeBusinessCoverage binds replay qualification to the current closed
// pool/factory scope without reclassifying uncommitted system observations.
func VerifyNativeBusinessCoverage(ctx context.Context, chain config.Chain, coverage VerifiedReceiptCoverage) error {
	addresses := nativeBusinessAddresses(chain, coverage.Block)
	if len(addresses) == 0 {
		return nil
	}
	if _, err := coverage.SelectBusinessLogs(addresses, CanonicalTransactionEvents); err != nil {
		return err
	}
	if coverage.Evidence != nil && coverage.Evidence.SAE != nil {
		groups := make([][]Receipt, 0, len(coverage.Evidence.SAE.Window))
		for _, block := range coverage.Evidence.SAE.Window {
			groups = append(groups, block.Receipts)
		}
		return verifyReceiptPoolTransitions(ctx, chain, groups...)
	}
	return verifyReceiptPoolTransitions(ctx, chain, coverage.CanonicalReceipts)
}

// RecheckQualifiedBlock is the final canonical check for normal Factory reads.
// It shares the original body/receipt/witness budget and settling authority.
func (a *Adapter) RecheckQualifiedBlock(ctx context.Context, block RawBlock) error {
	check, err := a.recheckBlock(ctx, block)
	if err != nil {
		return err
	}
	if !sameReceiptAnchor(block, check) {
		return errors.New("ANCHOR_REORGED")
	}
	return ctx.Err()
}

// RecheckNativeReceiptEvidence attaches archived, fully verified inputs to a
// fresh native body session, then checks target and successor canonicality. The
// original read budget covers evidence verification and both final anchors.
func (a *Adapter) RecheckNativeReceiptEvidence(ctx context.Context, block RawBlock, evidence NativeReceiptEvidence) error {
	if a.Chain.BlockIntegrity != ChainNativeCommitmentsV2 || block.nativeSession == nil || block.nativeSession.ctx != ctx {
		return errors.New("NATIVE_NORMAL_BODY_PROOF_REQUIRED")
	}
	coverage, err := a.verifyArchivedReceiptCoverage(ctx, block, evidence)
	if err != nil {
		return err
	}
	block.NativeCoverage = &coverage
	return a.RecheckQualifiedBlock(ctx, block)
}

func (a *Adapter) verifyArchivedReceiptCoverage(ctx context.Context, block RawBlock, evidence NativeReceiptEvidence) (coverage VerifiedReceiptCoverage, err error) {
	session := block.nativeSession
	session.mu.Lock()
	defer session.mu.Unlock()
	limits, err := session.available()
	if err != nil {
		return coverage, err
	}
	defer session.rejectOnError(&err)
	coverage, err = VerifyNativeReceiptEvidence(ctx, a.Chain.Key, block, evidence, limits)
	if err != nil {
		return coverage, err
	}
	if err = session.consume(coverage.ProofBytesUsed); err != nil {
		return coverage, err
	}
	return coverage, VerifyNativeBusinessCoverage(ctx, a.Chain, coverage)
}

func (a *Adapter) recheckNativeSettling(ctx context.Context, coverage VerifiedReceiptCoverage, limits ReceiptProofLimits) (int, error) {
	if coverage.Evidence == nil || coverage.Evidence.SAE == nil {
		return 0, nil
	}
	return readNativeProofByProvider(ctx, a, limits, func(reader *nativeProofReader) (int, error) {
		err := reader.recheckSettlingHeader(coverage.Evidence.SAE.Headers)
		return limits.MaxBytes - reader.budget.remaining, err
	})
}

func (reader *nativeProofReader) recheckSettlingHeader(headers []json.RawMessage) error {
	if len(headers) < 2 {
		return errors.New("SAE_PROOF_RANGE_INVALID")
	}
	if err := reader.budget.charge(2*len(headers[len(headers)-1]) + 256); err != nil {
		return err
	}
	expected, err := VerifyChainHeaderJSON(reader.ctx, reader.chainKey, headers[len(headers)-1])
	if err != nil {
		return err
	}
	raw, err := reader.call("eth_getBlockByNumber", []any{expected.Block.Number, false})
	if err != nil {
		return err
	}
	if err = reader.budget.charge(len(raw) + 256); err != nil {
		return err
	}
	actual, err := VerifyChainHeaderJSON(reader.ctx, reader.chainKey, raw)
	if err != nil {
		return err
	}
	if err = checkBlockReference(reader.ctx, reader.chainKey, actual.Block); err != nil {
		return err
	}
	if !sameReceiptAnchor(expected.Block, actual.Block) {
		return errNativeSettlingAnchorChanged
	}
	return reader.ctx.Err()
}

// ReadNativeContractAccountProof consumes a normal native block's shared read
// session. The exact receipt/state authority is reverified before a logical
// contract key may be mapped to the physical eth_getProof request.
func (a *Adapter) ReadNativeContractAccountProof(ctx context.Context, block RawBlock, address string, logicalKeys []string) (VerifiedContractAccountCommitment, error) {
	batch := accountProofBatch{adapter: a, block: block, ctx: ctx}
	return batch.read(address, logicalKeys)
}

// A batch is private to one synchronous pool read. The first account verifies
// the receipt evidence and scope. Later accounts prove new MPT paths against
// the copied execution anchor and prefer the last verified proof endpoint.
// Every attempt consumes the same block session budget.
type accountProofBatch struct {
	adapter  *Adapter
	block    RawBlock
	ctx      context.Context
	anchor   *ExecutionStateAnchor
	endpoint proofEndpointIdentity
}

func (batch *accountProofBatch) read(address string, logicalKeys []string) (out VerifiedContractAccountCommitment, err error) {
	a, block, ctx := batch.adapter, batch.block, batch.ctx
	if err = ctx.Err(); err != nil {
		return out, err
	}
	if a.Chain.BlockIntegrity != ChainNativeCommitmentsV2 || block.nativeSession == nil || block.nativeSession.ctx != ctx || block.NativeCoverage == nil || block.NativeCoverage.Evidence == nil {
		return out, errors.New("NATIVE_NORMAL_BODY_PROOF_REQUIRED")
	}
	s := block.nativeSession
	s.mu.Lock()
	defer s.mu.Unlock()
	limits, err := s.available()
	if err != nil {
		return out, err
	}
	// Validate untrusted request shape/encoding before any proof IO.
	preflight := receiptProofBudget{remaining: limits.MaxBytes}
	anchor := batch.anchor
	if anchor == nil {
		anchor = block.NativeCoverage.StateAnchor
	}
	if anchor == nil {
		return out, errors.New("EXECUTION_STATE_TARGET_NOT_DIRECTLY_SETTLED")
	}
	plan, err := planContractStorage(ctx, ContractStorageSource{ChainKey: a.Chain.Key, GenesisHash: a.Chain.Genesis}, *anchor, logicalKeys, &preflight)
	if err != nil {
		return out, err
	}
	if !receiptHex(address, 20) {
		return out, errors.New("STATE_PROOF_REQUEST_INVALID")
	}
	// After proof work starts, a terminal error invalidates the whole block
	// read. A failed proof or its partial work cannot enter a later pool read.
	defer func() {
		if err != nil {
			s.reject()
		}
	}()
	planCost := limits.MaxBytes - preflight.remaining
	if err = s.consume(planCost); err != nil {
		return out, err
	}
	limits, err = s.available()
	if err != nil {
		return out, err
	}
	coverageCost := 0
	if batch.anchor == nil {
		coverage, err := VerifyNativeReceiptEvidence(ctx, a.Chain.Key, block, *block.NativeCoverage.Evidence, limits)
		if err != nil {
			return out, err
		}
		if err = s.consume(coverage.ProofBytesUsed); err != nil {
			return out, err
		}
		if err = VerifyNativeBusinessCoverage(ctx, a.Chain, coverage); err != nil {
			return out, err
		}
		anchor, err := coverage.TargetStateAnchor()
		if err != nil {
			return out, err
		}
		coverageCost = coverage.ProofBytesUsed
		if coverage.opMessagePasserRoot != "" {
			used, err := batch.verifyOPMessagePasserRoot(*anchor, coverage.opMessagePasserRoot)
			if err != nil {
				return out, err
			}
			coverageCost += used
		}
		batch.anchor = anchor
	}
	limits, err = s.available()
	if err != nil {
		return out, err
	}
	account, used, err := a.readNativeContractAccountProof(ctx, *batch.anchor, address, plan, limits, &batch.endpoint)
	if err != nil {
		return out, err
	}
	if err = s.consume(used); err != nil {
		return out, err
	}
	account.ProofBytesUsed += planCost + coverageCost
	return account, nil
}
