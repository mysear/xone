package evm

import (
	"context"
	"encoding/json"
	"errors"
	"slices"
	"strings"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
)

const NativeHistoryArchiveKind = "native-history-proof/v2"

type NativeHistoryArchive struct {
	Kind     string                `json:"source_kind"`
	Evidence NativeHistoryEvidence `json:"evidence"`
}

func DecodeNativeHistoryArchive(raw []byte) (NativeHistoryArchive, error) {
	var archive NativeHistoryArchive
	if err := rejectDuplicateReceiptKeys(raw); err != nil {
		return archive, err
	}
	if err := json.Unmarshal(raw, &archive); err != nil {
		return archive, err
	}
	if archive.Kind != NativeHistoryArchiveKind {
		return archive, errors.New("HISTORY_NATIVE_ARCHIVE_IDENTITY")
	}
	return archive, nil
}

type NativeHistoryEvidence struct {
	OPPackedFeeInputs   *OPPackedFeeInputs        `json:"op_packed_fee_inputs,omitempty"`
	OPRegolithFeeInputs *OPRegolithFeeInputs      `json:"op_regolith_fee_inputs,omitempty"`
	SchemaVersion       uint64                    `json:"schema_version"`
	ScopeDatasetID      string                    `json:"scope_dataset_id"`
	DatasetID           string                    `json:"dataset_id"`
	NativeSemanticsID   string                    `json:"native_semantics_id"`
	Block               RawBlock                  `json:"block"`
	Evidence            NativeReceiptEvidence     `json:"evidence"`
	Facts               domain.FactBatch          `json:"facts"`
	Candidates          []ingest.FactoryCandidate `json:"candidates"`
}

// SupportingBlockRefs projects the headers retained in a verified native
// proof for the owner's final commit check. The target has its own fact row.
func (e NativeHistoryEvidence) SupportingBlockRefs(ctx context.Context) ([]domain.BlockRef, error) {
	var headers []json.RawMessage
	if e.Evidence.SAE != nil {
		headers = e.Evidence.SAE.Headers
	} else if len(e.Evidence.OPFeeParent) != 0 {
		headers = []json.RawMessage{e.Evidence.OPFeeParent}
	} else if len(e.Evidence.EthereumFeeParent) != 0 {
		headers = []json.RawMessage{e.Evidence.EthereumFeeParent}
	}
	refs := make([]domain.BlockRef, 0, len(headers))
	for _, raw := range headers {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		var block struct {
			Number     string `json:"number"`
			Hash       string `json:"hash"`
			ParentHash string `json:"parentHash"`
			Timestamp  string `json:"timestamp"`
		}
		if err := json.Unmarshal(raw, &block); err != nil {
			return nil, err
		}
		if block.Number == e.Block.Number {
			continue
		}
		ref, err := blockReference(e.Evidence.ChainKey, RawBlock{
			Number: block.Number, Hash: block.Hash,
			ParentHash: block.ParentHash, Timestamp: block.Timestamp,
		})
		if err != nil {
			return nil, err
		}
		refs = append(refs, ref)
	}
	return refs, nil
}

// ValidateEnvelope checks the closed history scope and all projected target
// identities before accepting the serialized artifact. The native proof
// itself must still be independently verified during replay.
func (e NativeHistoryEvidence) ValidateEnvelope(chain config.Chain) (domain.BlockRef, error) {
	// Legacy archives keep their original decoder and pool scope.
	scope, err := historyDatasetID(chain, e.Facts.DecoderVersion)
	if err != nil || scope != e.ScopeDatasetID {
		return domain.BlockRef{}, errors.New("HISTORY_NATIVE_SCOPE_MISMATCH")
	}
	return e.validateTarget(chain)
}

func (e NativeHistoryEvidence) validateTarget(chain config.Chain) (domain.BlockRef, error) {
	var empty domain.BlockRef
	if e.SchemaVersion != 1 || !receiptHex("0x"+e.ScopeDatasetID, 32) || !receiptHex("0x"+e.DatasetID, 32) ||
		e.NativeSemanticsID == "" || e.Evidence.NativeSemanticsID != e.NativeSemanticsID ||
		e.Evidence.ChainKey != chain.Key || !strings.EqualFold(e.Evidence.GenesisHash, chain.Genesis) {
		return empty, errors.New("HISTORY_NATIVE_DATASET_MISMATCH")
	}
	ref, err := blockReference(chain.Key, e.Block)
	if err != nil {
		return empty, err
	}
	if len(e.Facts.Blocks) != 1 {
		return empty, errors.New("FACT_BLOCK_REQUIRED")
	}
	if err = e.Facts.Validate("BLOCK_COMMIT", ref); err != nil {
		return empty, err
	}
	for _, candidate := range e.Candidates {
		if candidate.Chain != chain.Key || candidate.Height != ref.Number || !strings.EqualFold(candidate.BlockHash, ref.Hash) {
			return empty, errors.New("HISTORY_NATIVE_FACTORY_TARGET_MISMATCH")
		}
	}
	return ref, nil
}

// NativeHistoryDatasetID adds the actual activation/header semantics to the
// closed, order-independent pool/factory/decoder scope. The queue scope ID
// remains distinct so crossing a fork does not silently change claim scope.
func NativeHistoryDatasetID(chain config.Chain, coverage VerifiedReceiptCoverage) (string, error) {
	return nativeHistoryDatasetID(chain, coverage, HistorySwapDecoderVersion(chain))
}

func nativeHistoryDatasetID(chain config.Chain, coverage VerifiedReceiptCoverage, version string) (string, error) {
	scope, err := historyDatasetID(chain, version)
	if err != nil {
		return "", err
	}
	return nativeHistoryDatasetIDForScope(chain, coverage, scope)
}

func nativeHistoryDatasetIDForScope(chain config.Chain, coverage VerifiedReceiptCoverage, scope string) (string, error) {
	if chain.BlockIntegrity != ChainNativeCommitmentsV2 || coverage.ChainKey != chain.Key || coverage.NativeSemanticsID == "" || coverage.NativeSemantics == nil {
		return "", errors.New("HISTORY_NATIVE_SEMANTICS_REQUIRED")
	}
	return domain.Hash(struct{ Version, Scope, NativeSemantics, Activation, ReceiptScope string }{"native-history-dataset/1", scope, coverage.NativeSemanticsID, coverage.ActivationID, coverage.NativeSemantics.ReceiptCoverageScope})
}
func buildNativeHistoryEvidence(chain config.Chain, b RawBlock, batch domain.FactBatch, candidates []ingest.FactoryCandidate) (NativeHistoryEvidence, error) {
	var out NativeHistoryEvidence
	if b.NativeCoverage == nil || b.NativeCoverage.Evidence == nil {
		return out, errors.New("HISTORY_NATIVE_EVIDENCE_REQUIRED")
	}
	if batch.DecoderVersion != HistorySwapDecoderVersion(chain) {
		return out, errors.New("HISTORY_SWAP_DECODER_SCOPE")
	}
	scope, err := HistoryDatasetID(chain)
	if err != nil {
		return out, err
	}
	dataset, err := NativeHistoryDatasetID(chain, *b.NativeCoverage)
	if err != nil {
		return out, err
	}
	return NativeHistoryEvidence{SchemaVersion: 1, ScopeDatasetID: scope, DatasetID: dataset, NativeSemanticsID: b.NativeCoverage.NativeSemanticsID, Block: b, Evidence: *b.NativeCoverage.Evidence, Facts: batch, Candidates: candidates, OPRegolithFeeInputs: b.NativeCoverage.OPRegolithFeeInputs, OPPackedFeeInputs: b.NativeCoverage.OPPackedFeeInputs}, nil
}
func VerifyNativeHistoryEvidence(ctx context.Context, chain config.Chain, e NativeHistoryEvidence) (domain.FactBatch, []ingest.FactoryCandidate, error) {
	var empty domain.FactBatch
	limits, err := NativeRuntimeLimits(chain)
	if err != nil {
		return empty, nil, err
	}
	ref, err := e.ValidateEnvelope(chain)
	if err != nil {
		return empty, nil, err
	}
	version := e.Facts.DecoderVersion
	coverage, err := VerifyNativeReceiptEvidence(ctx, chain.Key, e.Block, e.Evidence, limits)
	if err != nil {
		return empty, nil, err
	}
	if err = VerifyNativeBusinessCoverage(ctx, chain, coverage); err != nil {
		return empty, nil, err
	}
	// Old archives may omit this additive projection. If present, it must be
	// recreated from verified raw evidence; serialized trust/amounts do not win.
	if e.OPRegolithFeeInputs != nil {
		if err = verifyHistoryProjection(coverage.OPRegolithFeeInputs, e.OPRegolithFeeInputs, "HISTORY_OP_FEE_INPUT_PROJECTION_MISMATCH"); err != nil {
			return empty, nil, err
		}
	}
	if e.OPPackedFeeInputs != nil {
		if err = verifyHistoryProjection(coverage.OPPackedFeeInputs, e.OPPackedFeeInputs, "HISTORY_OP_PACKED_FEE_INPUT_PROJECTION_MISMATCH"); err != nil {
			return empty, nil, err
		}
	}
	dataset, err := nativeHistoryDatasetID(chain, coverage, version)
	if err != nil || dataset != e.DatasetID || coverage.NativeSemanticsID != e.NativeSemanticsID {
		return empty, nil, errors.New("HISTORY_NATIVE_DATASET_MISMATCH")
	}
	verifiedRef, err := blockReference(chain.Key, coverage.Block)
	if err != nil {
		return empty, nil, err
	}
	if verifiedRef != ref {
		return empty, nil, errors.New("HISTORY_NATIVE_ARCHIVE_IDENTITY")
	}
	facts, err := decodeBlockFacts(ctx, ref, coverage.CanonicalReceipts, chain.Pools, version)
	if err != nil {
		return empty, nil, err
	}
	adapter := Adapter{Chain: chain}
	candidates, err := adapter.historyCandidates(ctx, ref, coverage.CanonicalReceipts)
	if err != nil {
		return empty, nil, err
	}
	batch := domain.FactBatch{SchemaVersion: 1, DecoderVersion: version, Blocks: []domain.FactBlock{facts}}
	if err = batch.Validate("BLOCK_COMMIT", ref); err != nil {
		return empty, nil, err
	}
	if err = verifyHistoryProjection(batch, e.Facts, "HISTORY_NATIVE_FACT_PROJECTION_MISMATCH"); err != nil {
		return empty, nil, err
	}
	// Older archives retained factory events in provider receipt order.
	recordedCandidates := slices.Clone(e.Candidates)
	sortHistoryCandidates(recordedCandidates)
	if err = verifyHistoryProjection(candidates, recordedCandidates, "HISTORY_NATIVE_FACTORY_PROJECTION_MISMATCH"); err != nil {
		return empty, nil, err
	}
	return batch, candidates, ctx.Err()
}

func verifyHistoryProjection(expected, recorded any, mismatch string) error {
	want, err := domain.Hash(expected)
	if err != nil {
		return err
	}
	got, err := domain.Hash(recorded)
	if err != nil {
		return err
	}
	if want != got {
		return errors.New(mismatch)
	}
	return nil
}

func nativeRegistryID(chainKey string) (string, error) {
	genesis, err := knownBodyGenesis(chainKey)
	if err != nil {
		return "", err
	}
	// Source pins commit the activation tables; the registry version commits the
	// selection/encoding contract. Actual per-block ArbOS/fork IDs live above.
	header := ChainHeaderCommitment{Block: RawBlock{Number: "0x0", Timestamp: "0x0"}, HeaderEncoding: "native-activation-registry"}
	descriptor, err := ResolveNativeSemantics(chainKey, header)
	if err != nil {
		return "", err
	}
	return domain.Hash(struct {
		Version, Chain, Genesis string
		Pins                    map[string]string
		Coreth                  []nativeTimeFork
	}{"native-header-body-receipt-state/activation-registry-v2", chainKey, genesis, descriptor.SourcePins, corethNativeTimeForks})
}
