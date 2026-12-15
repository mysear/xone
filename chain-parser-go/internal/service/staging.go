package service

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"sync"
	"time"
	"xone/chain-parser-go/internal/bootstrap"
	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/journal"
)

type stateBlockReader interface {
	ReadComplete(context.Context, string) (domain.BlockRef, []domain.Pool, []domain.SwapFact, error)
}

type completeFactReader interface {
	ReadCompleteFacts(context.Context, string) (domain.BlockRef, []domain.Pool, domain.FactBlock, error)
}

func readCompleteFacts(ctx context.Context, reader stateBlockReader, tag string) (domain.BlockRef, []domain.Pool, domain.FactBlock, error) {
	if full, ok := reader.(completeFactReader); ok {
		return full.ReadCompleteFacts(ctx, tag)
	}
	block, pools, swaps, err := reader.ReadComplete(ctx, tag)
	return block, pools, domain.FactBlock{Block: block, Swaps: swaps}, err
}

const rawStagedProvider = "derived-state-from-recorded-rpc"
const rawStagedSwapProvider = "derived-state-from-recorded-rpc/v2"
const rawStagedSwapDecoderVersion = "staged-state/public-adapter-v2"

var errObservedHeadChanged = errors.New("INGEST_OBSERVED_HEAD_CHANGED")

func stagedProvider(chain config.Chain, pools []domain.Pool) string {
	version, _ := domain.SplitTridentSwapDecoder(evm.SwapJournalDecoder(chain, pools))
	switch version {
	case domain.NativeBNBV2SwapDecoder, domain.NativeBNBPancakeSwapDecoder, domain.NativeEthereumV2SwapDecoder, domain.NativeUniswapV3SwapDecoder, domain.NativeOPStackSwapDecoder, domain.NativeSlipstreamSwapDecoder, domain.NativeArbitrumSushiSwapDecoder:
		return rawStagedSwapProvider
	default:
		return rawStagedProvider
	}
}

func stagedDecoderVersion(provider string) string {
	switch provider {
	case rawStagedProvider:
		return RawStagedDecoderVersion
	case rawStagedSwapProvider:
		return rawStagedSwapDecoderVersion
	default:
		return ""
	}
}

// syncStaged runs under the chain actor. Source reads run concurrently; no
// worker touches lease/session state. Each window uses one source deadline
// with the existing commit/revocation reserve.
func (s *Service) syncStaged(ctx context.Context, ch config.Chain, current domain.Snapshot, target uint64, reader stateBlockReader) error {
	var headers forkHeaderReader
	if adapter, ok := reader.(*evm.Adapter); ok {
		headers = evm.TailHeaderReader{Adapter: adapter}
	}
	return s.syncStagedRuntime(ctx, ch, current, target, reader, headers, nil, nil)
}
func (s *Service) syncStagedRuntime(ctx context.Context, ch config.Chain, current domain.Snapshot, target uint64, reader stateBlockReader, headers forkHeaderReader, selection *RuntimeScopeSelection, tail map[uint64]domain.BlockRef) error {
	verificationChain := ch
	if adapter, ok := reader.(*evm.Adapter); ok {
		verificationChain = adapter.Chain
	}
	projectFacts := evm.SwapJournalFacts
	if _, complete := reader.(completeFactReader); complete {
		projectFacts = evm.NativeSwapJournalFacts
	}
	tracker := s.rawSources[ch.Key]
	if tracker == nil {
		return errors.New("STAGING_RAW_ARCHIVE_REQUIRED")
	}
	if tail != nil && headers == nil {
		return errors.New("STAGING_COMMIT_HEADER_READER_REQUIRED")
	}
	workers := int(ch.BlockStageWorkers)
	if workers == 0 {
		workers = 2
	}
	blockBytes := int64(s.cfg.Config.Journal.MaxBytes) * 2
	limits := ingest.Limits{
		Workers: workers, MaxTasks: workers,
		MaxBlockBytes: blockBytes, MaxBytes: blockBytes * int64(workers),
	}
	for current.Reference.Block.Number < target {
		if ctx.Err() != nil {
			return ctx.Err()
		}
		var stageDeadline time.Time
		if writer := s.session(ch.Key); writer != nil {
			if e := writer.heartbeat(ctx); e != nil {
				return e
			}
			stageDeadline = writer.renewed.Add(time.Duration(writer.cfg.Config.Control.LeaseTTLMS-writer.cfg.Config.Control.MinCommitMS) * time.Millisecond)
		}
		end := current.Reference.Block.Number + min(uint64(workers), target-current.Reference.Block.Number)
		base := current
		windowStarted := time.Now()
		windowReader := reader
		var bodyReads sync.Map
		if s.rawMaintenance != nil {
			protected := s.rawMaintenance.protectStagedReader(ch, base.Reference, reader)
			protected.onNativeBody = func(body *nativeBodyCapture) {
				bodyReads.Store(body.Block, body)
			}
			windowReader = protected
		}
		_, bounded := ctx.Deadline()
		pipe := &ingest.Pipeline{Chain: ch.Key, Archive: tracker.archive, Limits: limits,
			CommitPrefixOnStageFailure: bounded || !stageDeadline.IsZero(), StageDeadline: stageDeadline,
			Fetch: func(source context.Context, height uint64, limit int64) (ingest.Fetched, error) {
				block, pools, facts, e := readCompleteFacts(source, windowReader, fmt.Sprintf("0x%x", height))
				if e != nil {
					return ingest.Fetched{}, e
				}
				raw, e := json.Marshal(ingest.StagedPoolState{Block: block, Pools: pools, Swaps: facts.Swaps, Liquidity: facts.Liquidity, NativeV3: facts.NativeV3})
				if e != nil {
					return ingest.Fetched{}, errors.New("STAGING_ENCODING")
				}
				if int64(len(raw))*2 > limit {
					return ingest.Fetched{}, ingest.ErrBudget
				}
				return ingest.Fetched{Height: block.Number, Hash: block.Hash, ParentHash: block.ParentHash, ProviderID: stagedProvider(ch, pools), Raw: raw}, nil
			},
			Decode: func(_ context.Context, fetched ingest.Fetched) ([]byte, error) { return fetched.Raw, nil },
			Validate: func(ctx context.Context, fetched ingest.Fetched, raw []byte) error {
				var data ingest.StagedPoolState
				if json.Unmarshal(raw, &data) != nil || data.Block.ChainKey != ch.Key || data.Block.Number != fetched.Height || data.Block.Hash != fetched.Hash || data.Block.ParentHash != fetched.ParentHash {
					return errors.New("STAGING_IDENTITY")
				}
				if expected, pinned := tail[fetched.Height]; pinned && data.Block != expected {
					return errObservedHeadChanged
				}
				candidate := base
				candidate.Reference.Block = data.Block
				candidate.Pools = data.Pools
				if e := candidate.Validate(ch.Owner, ch.Assignment); e != nil {
					return e
				}
				return bootstrap.CheckFresh(candidate, uint64(time.Now().UnixMilli()), s.cfg.Config.MaxBaselineAgeMS(ch.Key))
			},
			Commit: func(ctx context.Context, expected ingest.Cursor, block ingest.Block) error {
				actual, ok := s.stores[ch.Key].Current()
				if !ok || actual.Reference != current.Reference || actual.Reference.Block.Number != expected.Height || actual.Reference.Block.Hash != expected.Hash {
					return errors.New("STAGING_COMMIT_FENCED")
				}
				var data ingest.StagedPoolState
				if json.Unmarshal(block.Decoded, &data) != nil {
					return errors.New("STAGING_ENCODING")
				}
				if !data.Block.Extends(actual.Reference.Block) {
					return errors.New("INGEST_BLOCK_CONTINUITY")
				}
				facts := data.Facts()
				if e := evm.VerifyNativePoolTransitions(verificationChain, actual.Pools, data.Pools, []domain.FactBlock{facts}); e != nil {
					return e
				}
				next := current
				next.Reference.Block = data.Block
				next.Reference.JournalSeq++
				next.Pools = data.Pools
				// A validated block can wait for earlier blocks in this window.
				if e := bootstrap.CheckFresh(next, uint64(time.Now().UnixMilli()), s.cfg.Config.MaxBaselineAgeMS(ch.Key)); e != nil {
					return e
				}
				if e := s.bindParliaSnapshot(ctx, &next); e != nil {
					return e
				}
				unit := journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: next,
					NormalizedFacts: projectFacts(ch, next.Pools, []domain.FactBlock{facts}, nil)}
				if s.rawMaintenance != nil {
					captured, _ := bodyReads.Load(data.Block)
					body, _ := captured.(*nativeBodyCapture)
					if e := s.rawMaintenance.publishStaged(ctx, unit, selection, body); e != nil {
						return e
					}
				} else if writer := s.session(ch.Key); writer != nil {
					if e := writer.publishOwner(ctx, unit, nil, s.runtimeScopeGate(ctx, selection, next)); e != nil {
						return e
					}
				} else if e := s.stores[ch.Key].ApplyLocalGuard(unit, s.runtimeScopeGate(ctx, selection, next)); e != nil {
					return e
				}
				s.traceBlock(ch.Key, "staged", windowStarted, next.Reference.Block, &next.Reference, false, nil)
				current = next
				return nil
			},
		}
		cursor := ingest.Cursor{Height: current.Reference.Block.Number, Hash: current.Reference.Block.Hash}
		var e error
		if headers == nil {
			_, e = pipe.Run(ctx, cursor, end)
		} else {
			_, e = pipe.RunChecked(ctx, cursor, end, func(source context.Context, block ingest.Block) error {
				return s.recheckStagedAnchor(source, ch, headers, block)
			})
		}
		if e != nil {
			return e
		}
	}
	return nil
}

// The staging worker may have validated this block before an earlier height
// committed. Qualify the same reference again when it reaches the commit actor.
func (s *Service) recheckStagedAnchor(ctx context.Context, ch config.Chain, headers forkHeaderReader, block ingest.Block) error {
	var staged struct {
		Block domain.BlockRef `json:"block"`
	}
	if json.Unmarshal(block.Decoded, &staged) != nil || staged.Block.ChainKey != ch.Key || staged.Block.Number != block.Height ||
		staged.Block.Hash != block.Hash || staged.Block.ParentHash != block.ParentHash {
		return errors.New("STAGING_IDENTITY")
	}
	// The actor may renew after a staging timeout. The fresh read still
	// leaves the commit reserve and does not extend any running worker.
	if writer := s.session(ch.Key); writer != nil {
		if err := writer.heartbeat(ctx); err != nil {
			return err
		}
	}
	ctx = evm.WithPinnedBlockReference(ctx, staged.Block)
	observed, err := s.readObservedHeader(ctx, ch, headers, fmt.Sprintf("0x%x", block.Height))
	if errors.Is(err, evm.ErrPinnedBlockMismatch) {
		return errors.Join(errObservedHeadChanged, err)
	}
	if err != nil {
		return err
	}
	if observed != staged.Block {
		return errObservedHeadChanged
	}
	return ctx.Err()
}
