package evm

import (
	"context"
	"errors"
	"sort"
	"strings"
	"time"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
)

var ErrHistoryCatalogBudget = errors.New("HISTORY_CATALOG_BUDGET")
var ErrHistoryCatalogDeadline = errors.New("HISTORY_CATALOG_DEADLINE")

// ErrHistoryArchiveIncompatible means a new receipt proof is needed for replay.
var ErrHistoryArchiveIncompatible = errors.New("HISTORY_ARCHIVE_EVIDENCE_INCOMPATIBLE")

type historyArchiveProjection struct {
	evidence NativeHistoryEvidence
	used     bool
}

type historyArchiveAnchorCheckError struct{ error }

func (e *historyArchiveAnchorCheckError) Unwrap() error { return e.error }

func verifyHistoryArchiveReceipts(ctx context.Context, chain string, block RawBlock, archived NativeReceiptEvidence, limits ReceiptProofLimits) (VerifiedReceiptCoverage, error) {
	if check := blockReferenceCheck(ctx); check != nil {
		ctx = context.WithValue(ctx, blockReferenceCheckKey{}, func(ref domain.BlockRef) error {
			err := check(ref)
			if err != nil && !errors.Is(err, ErrPinnedBlockMismatch) {
				// Local lookup failures do not invalidate the archived proof.
				return &historyArchiveAnchorCheckError{err}
			}
			return err
		})
	}
	coverage, err := VerifyNativeReceiptEvidence(ctx, chain, block, archived, limits)
	var local *historyArchiveAnchorCheckError
	if errors.As(err, &local) {
		return coverage, local.error
	}
	if err != nil && ctx.Err() == nil && !errors.Is(err, context.Canceled) && !errors.Is(err, context.DeadlineExceeded) {
		// The archived proof did not satisfy the current verification rules
		// or fit the allowance available after checking the opening block.
		err = errors.Join(ErrHistoryArchiveIncompatible, err)
	}
	return coverage, err
}

// ReadFacts reads public execution facts for an explicit historical height.
// It never calls eth_call, getStorageAt or historical account APIs. Coverage is
// the configured swap decoder and pool scope.
// The outer deadline includes all receipts, witnesses and the final anchor read.
func (a *Adapter) ReadFacts(ctx context.Context, tag string) (domain.FactBatch, error) {
	// Native evidence commits both the facts and the factory projection.
	facts, _, err := a.readHistoryBlock(ctx, tag, a.Chain.BlockIntegrity == ChainNativeCommitmentsV2, nil)
	return facts, err
}

// ReadFactsAndCatalog also returns creation-event hints from configured factory
// deployments. These are history candidates, not admitted current pool states.
func (a *Adapter) ReadFactsAndCatalog(ctx context.Context, tag string) (domain.FactBatch, []ingest.FactoryCandidate, error) {
	return a.readHistoryBlock(ctx, tag, true, nil)
}

// ReprojectHistory uses committed native receipt bytes under the active pool,
// factory and decoder scope. The caller must bind the archive to its original
// owner receipt. Live canonical and witness checks qualify the raw data again.
// If the opening block differs, its receipts are acquired directly under the
// same proof session. The boolean reports whether the archive was selected.
func (a *Adapter) ReprojectHistory(ctx context.Context, tag string, archived NativeHistoryEvidence) (domain.FactBatch, []ingest.FactoryCandidate, bool, error) {
	if a.Chain.BlockIntegrity != ChainNativeCommitmentsV2 {
		return domain.FactBatch{}, nil, false, errors.New("HISTORY_NATIVE_SEMANTICS_REQUIRED")
	}
	if _, err := archived.validateTarget(a.Chain); err != nil {
		return domain.FactBatch{}, nil, true, errors.Join(ErrHistoryArchiveIncompatible, err)
	}
	projection := historyArchiveProjection{evidence: archived}
	batch, candidates, err := a.readHistoryBlock(ctx, tag, true, &projection)
	return batch, candidates, projection.used, err
}

func (a *Adapter) readHistoryBlock(ctx context.Context, tag string, includeCatalog bool, projection *historyArchiveProjection) (domain.FactBatch, []ingest.FactoryCandidate, error) {
	var empty domain.FactBatch
	if _, e := canonicalIndex(tag); e != nil {
		return empty, nil, errors.New("HISTORY_EXPLICIT_HEIGHT_REQUIRED")
	}
	if a.Client == nil || a.Client.HTTP == nil || a.Client.HTTP.Timeout <= 0 || a.Client.MaxBytes <= 0 {
		return empty, nil, errors.New("HISTORY_SOURCE_BUDGET")
	}
	ctx, cancel := context.WithTimeout(ctx, a.Client.HTTP.Timeout)
	defer cancel()
	b, e := a.readBlock(ctx, tag, true)
	if e != nil {
		return empty, nil, e
	}
	if b.Number != tag {
		return empty, nil, errors.New("HISTORY_BLOCK_HEIGHT")
	}
	observed, e := blockReference(a.Chain.Key, b)
	if e != nil {
		return empty, nil, e
	}
	var receipts []Receipt
	var archivedReceipts *NativeReceiptEvidence
	if projection != nil && sameReceiptAnchor(projection.evidence.Block, b) {
		projection.used = true
		archivedReceipts = &projection.evidence.Evidence
	}
	b, receipts, e = a.readQualifiedReceipts(ctx, b, false, archivedReceipts)
	if e != nil {
		if archivedReceipts != nil && (errors.Is(e, errNativeReceiptWitnessTargetDisagreement) || errors.Is(e, errNativeSettlingAnchorChanged)) {
			e = errors.Join(ErrHistoryArchiveIncompatible, e)
		}
		return empty, nil, e
	}
	if archivedReceipts != nil {
		archived := &projection.evidence
		dataset, err := nativeHistoryDatasetIDForScope(a.Chain, *b.NativeCoverage, archived.ScopeDatasetID)
		if err != nil || dataset != archived.DatasetID || b.NativeCoverage.NativeSemanticsID != archived.NativeSemanticsID {
			return empty, nil, errors.Join(ErrHistoryArchiveIncompatible, errors.New("HISTORY_NATIVE_DATASET_MISMATCH"))
		}
	}
	ref, e := blockReference(a.Chain.Key, b)
	if e != nil {
		return empty, nil, e
	}
	if ref != observed {
		return empty, nil, errors.New("HISTORY_ANCHOR_CHANGED")
	}
	version := HistorySwapDecoderVersion(a.Chain)
	facts, e := decodeBlockFacts(ctx, ref, receipts, a.Chain.Pools, version)
	if e != nil {
		return empty, nil, e
	}
	batch := domain.FactBatch{SchemaVersion: 1, DecoderVersion: version, Blocks: []domain.FactBlock{facts}}
	if e = ctx.Err(); e != nil {
		return empty, nil, e
	}
	if e = batch.Validate("BLOCK_COMMIT", ref); e != nil {
		return empty, nil, e
	}
	var candidates []ingest.FactoryCandidate
	if includeCatalog {
		candidates, e = a.historyCandidates(ctx, ref, receipts)
		if e != nil {
			return empty, nil, e
		}
	}
	after, e := a.recheckBlock(ctx, b)
	if e != nil {
		if errors.Is(e, errNativeAnchorReorged) {
			e = errors.New("HISTORY_ANCHOR_CHANGED")
			if archivedReceipts != nil {
				e = errors.Join(ErrHistoryArchiveIncompatible, e)
			}
		} else if archivedReceipts != nil && errors.Is(e, errNativeSettlingAnchorChanged) {
			e = errors.Join(ErrHistoryArchiveIncompatible, e)
		}
		return empty, nil, e
	}
	if !sameReceiptAnchor(b, after) {
		return empty, nil, errors.New("HISTORY_ANCHOR_CHANGED")
	}
	if a.Chain.BlockIntegrity == ChainNativeCommitmentsV2 {
		if a.OnHistoryEvidence == nil {
			return empty, nil, errors.New("HISTORY_NATIVE_EVIDENCE_SINK_REQUIRED")
		}
		record, err := buildNativeHistoryEvidence(a.Chain, b, batch, candidates)
		if err != nil {
			return empty, nil, err
		}
		if err = a.OnHistoryEvidence(ctx, record); err != nil {
			return empty, nil, err
		}
	}
	if e = ctx.Err(); e != nil {
		return empty, nil, e
	}
	return batch, candidates, nil
}

func (a *Adapter) historyCandidates(ctx context.Context, ref domain.BlockRef, receipts []Receipt) (_ []ingest.FactoryCandidate, err error) {
	cfg := a.Chain.DynamicCatalog
	if cfg == nil {
		return nil, nil
	}
	if cfg.MaxCandidates < 1 || len(cfg.Sources) > 256 {
		return nil, ErrHistoryCatalogBudget
	}
	if cfg.TimeoutMS > 0 {
		parent := ctx
		var cancel context.CancelFunc
		ctx, cancel = context.WithTimeout(ctx, time.Duration(cfg.TimeoutMS)*time.Millisecond)
		defer cancel()
		defer func() {
			if errors.Is(err, context.DeadlineExceeded) && parent.Err() == nil {
				err = errors.Join(ErrHistoryCatalogDeadline, err)
			}
		}()
	}
	max := min(cfg.MaxCandidates, domain.MaxHistoryFactoryCandidates)
	type activeSource struct {
		index int
		topic string
	}
	sources := map[string]activeSource{}
	for i, s := range cfg.Sources {
		if ref.Number >= s.Since && (s.Until == 0 || ref.Number <= s.Until) {
			sources[strings.ToLower(s.Address)] = activeSource{i, ingest.FactoryCreationTopic(s.Version)}
		}
	}
	out := []ingest.FactoryCandidate{}
	if len(sources) == 0 {
		return out, ctx.Err()
	}
	if cfg.MaxReceipts > 0 && len(receipts) > cfg.MaxReceipts {
		return nil, ErrHistoryCatalogBudget
	}
	remainingLogs := cfg.MaxLogs
	remainingBytes := int64(cfg.MaxBytes)
	for _, receipt := range receipts {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		if cfg.MaxLogs > 0 {
			if len(receipt.Logs) > remainingLogs {
				return nil, ErrHistoryCatalogBudget
			}
			remainingLogs -= len(receipt.Logs)
		}
		for _, log := range receipt.Logs {
			if e := ctx.Err(); e != nil {
				return nil, e
			}
			if cfg.MaxBytes > 0 {
				cost := int64(len(log.Address) + len(log.BlockHash) + len(log.TxHash) + len(log.Data) + 64)
				for _, topic := range log.Topics {
					cost += int64(len(topic))
				}
				if cost > remainingBytes {
					return nil, ErrHistoryCatalogBudget
				}
				remainingBytes -= cost
			}
			source, ok := sources[strings.ToLower(log.Address)]
			if !ok || len(log.Topics) == 0 || strings.ToLower(log.Topics[0]) != source.topic {
				continue
			}
			s := cfg.Sources[source.index]
			tx, txErr := canonicalIndex(log.TxIndex)
			index, logErr := canonicalIndex(log.Index)
			receiptTx, receiptErr := quantity(receipt.TxIndex)
			if txErr != nil || logErr != nil || receiptErr != nil || receiptTx != tx {
				return nil, errors.New("HISTORY_CATALOG_EVENT_POSITION")
			}
			if log.Removed || !strings.EqualFold(log.TxHash, receipt.TxHash) ||
				!strings.EqualFold(log.BlockHash, ref.Hash) || !strings.EqualFold(receipt.BlockHash, ref.Hash) {
				return nil, errors.New("HISTORY_CATALOG_RECEIPT_BINDING")
			}
			c, e := ingest.DecodeFactoryEvent(
				ingest.FactoryBlock{Chain: ref.ChainKey, Anchor: ingest.Cursor{Height: ref.Number, Hash: ref.Hash}},
				ingest.FactorySource{Address: strings.ToLower(s.Address), Version: s.Version, ProvenanceID: s.ProvenanceID},
				ingest.FactoryLog{TransactionHash: log.TxHash, TransactionIndex: tx, LogIndex: index, Topics: log.Topics, Data: log.Data},
			)
			if e != nil {
				return nil, e
			}
			if !s.AllowsTokens(c.Token0, c.Token1) {
				continue
			}
			c.ID = domain.SwapEventID(ref, tx, index)
			if len(out) >= max {
				return nil, ErrHistoryCatalogBudget
			}
			out = append(out, c)
		}
	}
	sortHistoryCandidates(out)
	for i := 1; i < len(out); i++ {
		if out[i].LogIndex == out[i-1].LogIndex ||
			out[i].TransactionIndex < out[i-1].TransactionIndex {
			return nil, errors.New("HISTORY_CATALOG_EVENT_POSITION")
		}
	}
	return out, ctx.Err()
}

func sortHistoryCandidates(candidates []ingest.FactoryCandidate) {
	sort.SliceStable(candidates, func(i, j int) bool {
		return candidates[i].LogIndex < candidates[j].LogIndex
	})
}

// HistoryDatasetID names the exact configured swap facts and factory candidate scope.
// It includes decoder and integrity semantics, deployment intervals/provenance,
// tokens and pool identity. Reordering does not change it. It is not a market-
// completeness claim; pools discovered later require an explicit scope update.
func HistoryDatasetID(chain config.Chain) (string, error) {
	return historyDatasetID(chain, HistorySwapDecoderVersion(chain))
}

func historyDecoderInScope(chain config.Chain, version string) bool {
	current, v4, infinity := domain.SplitSingletonHistoryDecoder(HistorySwapDecoderVersion(chain))
	transitions := strings.HasSuffix(version, domain.SingletonHistoryTransitionsSuffix)
	version, wantsV4, wantsInfinity := domain.SplitSingletonHistoryDecoder(version)
	if wantsV4 > v4 || wantsInfinity && !infinity || transitions && (wantsV4 == 1 || wantsV4 == 0 && !wantsInfinity) {
		return false
	}
	withoutState, _, _ := domain.SplitConcentratedStateDecoder(current)
	withoutCL := strings.TrimSuffix(withoutState, domain.CLLiquidityDecoderSuffix)
	withoutLiquidity := strings.TrimSuffix(withoutCL, domain.PairLiquidityDecoderSuffix)
	base, trident := strings.CutSuffix(withoutLiquidity, domain.TridentLiquidityDecoderSuffix)
	if version == domain.LegacyV2SwapDecoder || trident && version == base+domain.TridentShareDecoderSuffix {
		return true
	}
	// Enabling a newer protocol can change the current decoder's base. The
	// older pair decoder still replays only pools eligible under the V2 base.
	if !wantsInfinity && wantsV4 == 0 && version == domain.LegacyV2SwapDecoder+domain.PairLiquidityDecoderSuffix &&
		withLiquidityDecoders(chain, domain.LegacyV2SwapDecoder) == version {
		return true
	}
	for _, decoder := range []string{current, withoutState, withoutCL, withoutLiquidity} {
		if version == decoder ||
			base == domain.AvalancheLFJHistoryDecoder && version == domain.AvalancheLFJLegacyHistoryDecoder+strings.TrimPrefix(decoder, base) {
			return true
		}
	}
	return false
}

func historyDatasetID(chain config.Chain, version string) (string, error) {
	if domain.ValidateChain(chain.Key) != nil || len(chain.Pools) > 100000 {
		return "", errors.New("HISTORY_SCOPE_LIMIT")
	}
	if !historyDecoderInScope(chain, version) {
		// Replay each prior decoder against its original pool coverage.
		previous := chain
		base, _ := domain.SplitTridentSwapDecoder(domain.SettlementDecoderBase(version))
		switch base {
		case domain.NativeAvalancheV3HistoryDecoder:
			previous.LfjV21Journal = false
		case domain.NativeUniswapV3SwapDecoder:
			previous.SushiV2Journal = false
			previous.OPStackSwapJournal = false
			previous.SlipstreamJournal = false
		case domain.NativeOPStackSwapDecoder:
			previous.SlipstreamJournal = false
		case domain.NativeBNBV2SwapDecoder:
			previous.PancakeV3Journal = false
		default:
			return "", errors.New("HISTORY_SWAP_DECODER_SCOPE")
		}
		if !historyDecoderInScope(previous, version) {
			return "", errors.New("HISTORY_SWAP_DECODER_SCOPE")
		}
	}
	pools := []config.PoolConfig{}
	seen := map[string]bool{}
	_, v4, infinity := domain.SplitSingletonHistoryDecoder(version)
	for _, p := range chain.Pools {
		if !swapFactPool(chain.Key, p, version) && !singletonHistoryPoolEnabled(p, v4, infinity) {
			continue
		}
		key := strings.ToLower(p.ID)
		if key == "" || seen[key] {
			return "", errors.New("HISTORY_SCOPE_DUPLICATE")
		}
		seen[key] = true
		pools = append(pools, p)
	}
	sort.Slice(pools, func(i, j int) bool { return pools[i].ID < pools[j].ID })
	var factories *config.DynamicCatalogConfig
	if chain.DynamicCatalog != nil {
		copy := *chain.DynamicCatalog
		if len(copy.Sources) > 256 {
			return "", errors.New("HISTORY_FACTORY_SCOPE_LIMIT")
		}
		copy.Sources = append([]config.FactoryDeployment(nil), copy.Sources...)
		factoriesSeen := map[string]bool{}
		for _, source := range copy.Sources {
			key := strings.ToLower(source.Address)
			if key == "" || factoriesSeen[key] {
				return "", errors.New("HISTORY_FACTORY_SCOPE_DUPLICATE")
			}
			factoriesSeen[key] = true
		}
		sort.Slice(copy.Sources, func(i, j int) bool { return copy.Sources[i].Address < copy.Sources[j].Address })
		factories = &copy
	}
	scope, err := domain.Hash(struct {
		Version, Chain, Genesis, Integrity string
		Pools                              []config.PoolConfig
		Factories                          *config.DynamicCatalogConfig
	}{version + "+factory-creation/1+chain-receipt-root-witness/1", chain.Key, chain.Genesis, chain.BlockIntegrity, pools, factories})
	if err != nil {
		return "", err
	}
	if chain.BlockIntegrity != ChainNativeCommitmentsV2 {
		return scope, nil
	}
	registry, err := nativeRegistryID(chain.Key)
	if err != nil {
		return "", err
	}
	return domain.Hash(struct{ Version, ClosedScope, NativeRegistry string }{"native-history-scope/2", scope, registry})

}
