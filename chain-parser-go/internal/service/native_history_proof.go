package service

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"time"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/reducer"
	"xone/chain-parser-go/internal/rpc"
)

type nativeHistoryArchive = evm.NativeHistoryArchive

var errHistoryArchiveReprojection = errors.New("HISTORY_ARCHIVE_REPROJECTION_RETRY")

// Install at source construction; scope copies retain the same responsibility
// sink. The artifact has its own kind, so no derived proof is presented as an
// actual JSON-RPC response.
func (h *historyPublicSource) installNativeHistoryEvidence() {
	chain := h.adapter.Chain
	h.adapter.OnHistoryEvidence = func(ctx context.Context, evidence evm.NativeHistoryEvidence) error {
		return h.captureNativeHistoryEvidence(ctx, chain, evidence)
	}
}
func (h *historyPublicSource) captureNativeHistoryEvidence(ctx context.Context, chain config.Chain, evidence evm.NativeHistoryEvidence) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	group, _ := ctx.Value(rawCaptureKey{}).(*rawCapture)
	if group == nil || h.recorder == nil || h.recorder.archive == nil {
		return errors.New("HISTORY_NATIVE_CAPTURE_RESPONSIBILITY_REQUIRED")
	}
	limits, err := evm.NativeRuntimeLimits(chain)
	if err != nil {
		return err
	}
	target, err := evidence.ValidateEnvelope(chain)
	if err != nil {
		return err
	}
	if evidence.Block.Number != fmt.Sprintf("0x%x", target.Number) {
		return errors.New("HISTORY_NATIVE_BLOCK_HEIGHT")
	}
	proofBlocks, err := evidence.SupportingBlockRefs(ctx)
	if err != nil {
		return err
	}
	raw, err := json.Marshal(nativeHistoryArchive{Kind: evm.NativeHistoryArchiveKind, Evidence: evidence})
	if err != nil {
		return err
	}
	if len(raw) > limits.MaxBytes {
		return ingest.ErrBudget
	}
	h.recordMu.Lock()
	defer h.recordMu.Unlock()
	if len(raw) > h.remaining {
		return errors.New("HISTORY_SOURCE_BUFFER_BUDGET")
	}
	recorder := h.recorder
	recorder.mu.Lock()
	recorder.sequence++
	sequence := recorder.sequence
	maintenance := recorder.maintenance
	recorder.mu.Unlock()
	group.mu.Lock()
	defer group.mu.Unlock()
	if group.Chain != recorder.chain || group.Sealed || len(group.Pins) >= group.Max {
		return errors.New("RAW_CAPTURE_CLOSED_OR_BUDGET")
	}
	pin := fmt.Sprintf("native-history-%s-%s-%d", recorder.boot, group.ID, sequence)
	// The owner binds the exact artifact digest and acquisition. Its Block inside
	// the envelope retains the canonical target identity and actual semantics ID.
	owner := ingest.Owner{Chain: recorder.chain, Height: target.Number, Hash: rawDigest(append([]byte(group.ID+"/"+fmt.Sprint(sequence)+"/"), raw...)), ProviderID: evm.NativeHistoryArchiveKind}
	var ref ingest.RawRef
	if maintenance != nil {
		ref, err = maintenance.putEvidencePinned(ctx, recorder.chain, owner, raw, pin)
	} else {
		ref, err = recorder.archive.PutPinned(owner, raw, pin)
	}
	if err != nil {
		return err
	}
	h.remaining -= len(raw)
	group.Pins = append(group.Pins, RawPin{Raw: ref, Reference: pin})
	if step, _ := ctx.Value(historyEvidenceContextKey{}).(*historyStepEvidence); step != nil {
		step.ReplayInput = ref.ID
		step.ProofBlocks = proofBlocks
	}
	recorder.mu.Lock()
	recorder.recent = &ref
	recorder.mu.Unlock()
	return ctx.Err()
}

// ReplayNativeHistoryEvidence rechecks the complete archived input under the
// current frozen pool/factory/decoder scope. Archive ownership and the actual
// fork-specific dataset are independent requirements.
func ReplayNativeHistoryEvidence(ctx context.Context, archive *ingest.Archive, ref ingest.RawRef, chain config.Chain) (domain.FactBatch, []ingest.FactoryCandidate, error) {
	evidence, err := readNativeHistoryEvidence(ctx, archive, ref, chain)
	if err != nil {
		return domain.FactBatch{}, nil, err
	}
	return evm.VerifyNativeHistoryEvidence(ctx, chain, evidence)
}

func readNativeHistoryEvidence(ctx context.Context, archive *ingest.Archive, ref ingest.RawRef, chain config.Chain) (evm.NativeHistoryEvidence, error) {
	var empty evm.NativeHistoryEvidence
	if err := ctx.Err(); err != nil {
		return empty, err
	}
	if archive == nil || ref.Owner.Chain != chain.Key || ref.Owner.ProviderID != evm.NativeHistoryArchiveKind {
		return empty, errors.New("HISTORY_NATIVE_ARCHIVE_IDENTITY")
	}
	limits, err := evm.NativeRuntimeLimits(chain)
	if err != nil {
		return empty, err
	}
	if ref.Bytes > int64(limits.MaxBytes) {
		return empty, ingest.ErrBudget
	}
	raw, err := archive.Read(ref)
	if err != nil {
		return empty, err
	}
	if len(raw) > limits.MaxBytes {
		return empty, ingest.ErrBudget
	}
	envelope, err := evm.DecodeNativeHistoryArchive(raw)
	if err != nil {
		return empty, err
	}
	if envelope.Evidence.Block.Number != fmt.Sprintf("0x%x", ref.Owner.Height) {
		return empty, errors.New("HISTORY_NATIVE_ARCHIVE_IDENTITY")
	}
	return envelope.Evidence, ctx.Err()
}

func (h *historyPublicSource) readHistoryProjection(ctx context.Context, adapter *evm.Adapter, claim reducer.HistoryClaim, height uint64) (domain.FactBatch, []ingest.FactoryCandidate, error) {
	tag := fmt.Sprintf("0x%x", height)
	if h.queue == nil || claim.Token == "" || adapter.Chain.BlockIntegrity != evm.ChainNativeCommitmentsV2 ||
		claim.PreviousError == errHistoryArchiveReprojection.Error() {
		return adapter.ReadFactsAndCatalog(ctx, tag)
	}
	previous, ref, err := h.queue.PreviousReplayInput(ctx, claim)
	if err != nil {
		return domain.FactBatch{}, nil, err
	}
	if ref.ID == "" {
		return adapter.ReadFactsAndCatalog(ctx, tag)
	}
	evidence, err := readNativeHistoryEvidence(ctx, h.recorder.archive, ref, adapter.Chain)
	if errors.Is(err, ingest.ErrRawReclaimed) || errors.Is(err, ingest.ErrOwnership) || errors.Is(err, ingest.ErrBudget) {
		return adapter.ReadFactsAndCatalog(ctx, tag)
	}
	if err != nil {
		return domain.FactBatch{}, nil, err
	}
	if err = validateHistoryReplayOwner(previous, evidence); err != nil {
		return domain.FactBatch{}, nil, err
	}
	batch, candidates, usedArchive, err := adapter.ReprojectHistory(ctx, tag, evidence)
	if err != nil {
		if usedArchive && !errors.Is(ctx.Err(), context.Canceled) && !errors.Is(err, rpc.ErrRecordingFailed) &&
			adapter.Client.ReceiptWitnessRetryAt(time.Now()).IsZero() && historyCatalogFailureCode(err) == "" {
			// The next claim gets its full proof and capture budgets for fresh
			// acquisition, including when the old settling successor moved.
			err = errors.Join(errHistoryArchiveReprojection, err)
		}
		return domain.FactBatch{}, nil, err
	}
	if step, _ := ctx.Value(historyEvidenceContextKey{}).(*historyStepEvidence); usedArchive && step != nil {
		step.Parents = append(step.Parents, previous.Group)
	}
	return batch, candidates, nil
}

func validateHistoryReplayOwner(previous reducer.HistoryRawReceipt, evidence evm.NativeHistoryEvidence) error {
	mismatch := errors.New("HISTORY_NATIVE_REPLAY_OWNER_MISMATCH")
	factsDigest, err := domain.Hash(evidence.Facts)
	if err != nil || factsDigest != previous.FactsDigest || evidence.ScopeDatasetID != previous.DatasetID ||
		len(evidence.Facts.Blocks) != 1 || evidence.Facts.Blocks[0].Block != previous.Block {
		return mismatch
	}
	catalog := historyCandidateProjection(evidence.Candidates)
	catalogDigest, err := domain.Hash(catalog)
	if err != nil {
		return mismatch
	}
	if catalogDigest != previous.CatalogDigest && len(catalog) == 0 {
		// Existing owner receipts may encode an empty projection as null.
		catalogDigest, err = domain.Hash([]reducer.HistoryCandidate(nil))
	}
	if err != nil || catalogDigest != previous.CatalogDigest {
		return mismatch
	}
	return nil
}
