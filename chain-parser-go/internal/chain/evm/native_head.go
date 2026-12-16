package evm

import (
	"context"
	"errors"
	"fmt"
	"maps"
	"slices"
	"strings"
	"time"

	"xone/chain-parser-go/internal/bootstrap"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

// All probes share the proof reader's deadline, byte budget, request policy
// and raw recorder. The header count also bounds work on distinct stale peers.
type nativeHeadProbe struct {
	reader      *nativeProofReader
	headersLeft int
	maxAgeMS    uint64
	seen        map[string]RawBlock
	firstStale  *rpc.Client
}

func newNativeHeadProbe(limits ReceiptProofLimits, tag string, maxAgeMS uint64) *nativeHeadProbe {
	if !movingHeadTag(tag) {
		maxAgeMS = 0
	}
	return &nativeHeadProbe{headersLeft: limits.MaxHeaders, maxAgeMS: maxAgeMS, seen: map[string]RawBlock{}}
}

func (p *nativeHeadProbe) header(tag string) (ChainHeaderCommitment, error) {
	var empty ChainHeaderCommitment
	if p.headersLeft == 0 {
		return empty, errors.New("NATIVE_HEAD_HEADER_BUDGET")
	}
	p.headersLeft--
	raw, err := p.reader.call("eth_getBlockByNumber", []any{tag, false})
	if err != nil {
		return empty, err
	}
	h, err := VerifyChainHeaderJSON(p.reader.ctx, p.reader.chainKey, raw)
	if err == nil && strings.HasPrefix(tag, "0x") && h.Block.Number != tag {
		return empty, errors.New("NATIVE_PROOF_HEIGHT")
	}
	return h, err
}

type nativeHeadView struct {
	tip        ChainHeaderCommitment
	settled    RawBlock
	successors []domain.BlockRef
}

// Two verified observations at one height must agree, even when a server
// changes its answer between a tag and a subsequent numeric lookup.
func (v nativeHeadView) remember(seen map[string]RawBlock) error {
	for _, b := range []RawBlock{v.tip.Block, v.settled} {
		if prior, ok := seen[b.Number]; ok && prior.Hash != b.Hash {
			return errors.New("NATIVE_HEAD_PROVIDER_DISAGREEMENT")
		}
		seen[b.Number] = b
	}
	return nil
}

func movingHeadTag(tag string) bool {
	return tag == "latest" || tag == "safe" || tag == "finalized"
}

func (p *nativeHeadProbe) observe(tag string) (nativeHeadView, error) {
	tip, err := p.header(tag)
	view := nativeHeadView{tip: tip, settled: tip.Block}
	if err != nil {
		return view, err
	}
	check := func(block RawBlock) error {
		if p.maxAgeMS == 0 {
			return nil
		}
		ms, err := checkedEVMTimestampMS(block.Timestamp)
		if err != nil {
			return err
		}
		return bootstrap.CheckTimestampMS(ms, uint64(time.Now().UnixMilli()), p.maxAgeMS)
	}
	if err = check(tip.Block); err != nil {
		return view, err
	}
	if tip.SettledHeight != nil {
		settled, successors, err := p.settledAncestor(tip)
		if err != nil {
			return view, err
		}
		view.settled = settled
		view.successors = successors
		return view, check(settled)
	}
	return view, nil
}

func (p *nativeHeadProbe) settledAncestor(tip ChainHeaderCommitment) (RawBlock, []domain.BlockRef, error) {
	height, _ := canonicalIndex(tip.Block.Number)
	target := *tip.SettledHeight
	if target > height || height-target > p.reader.limits.MaxLookahead {
		return RawBlock{}, nil, errors.New("NATIVE_HEAD_SETTLEMENT_LOOKAHEAD")
	}
	child := tip.Block
	successors := make([]domain.BlockRef, 0, height-target)
	for height > target {
		ref, err := blockReference(p.reader.chainKey, child)
		if err != nil {
			return RawBlock{}, nil, err
		}
		successors = append(successors, ref)
		height--
		parent, err := p.header(fmt.Sprintf("0x%x", height))
		if err != nil {
			return RawBlock{}, nil, err
		}
		childTime, _ := checkedEVMTimestampMS(child.Timestamp)
		parentTime, _ := checkedEVMTimestampMS(parent.Block.Timestamp)
		if child.ParentHash != parent.Block.Hash || parentTime > childTime {
			return RawBlock{}, nil, errors.New("NATIVE_HEAD_SETTLEMENT_ANCESTRY")
		}
		child = parent.Block
	}
	return child, successors, nil
}

func (p *nativeHeadProbe) confirm(number, hash string) error {
	h, err := p.header(number)
	if err != nil {
		return err
	}
	if h.Block.Hash != hash {
		return errors.New("NATIVE_HEAD_PROVIDER_DISAGREEMENT")
	}
	return nil
}

// A fresh view must preserve every verified height from an earlier attempt.
// When moving beyond a stale provider, also confirm the fresh numbered tip
// on that first stale provider before using it.
func (p *nativeHeadProbe) selectView(r *nativeProofReader, tag string) (nativeHeadView, error) {
	var empty nativeHeadView
	p.reader = r
	view, err := p.observe(tag)
	if err != nil && err != bootstrap.ErrBaselineTooOld {
		switch rpc.Classify(err) {
		case rpc.RateLimited, rpc.Transient, rpc.Unavailable, rpc.Deadline:
			// An Avalanche tip can be valid even if fetching its settled
			// ancestor failed. Protect that observation on any retry.
			if view.tip.Block.Number != "" {
				if conflict := view.remember(p.seen); conflict != nil {
					return empty, conflict
				}
			}
		}
		return empty, err
	}
	stale := err == bootstrap.ErrBaselineTooOld
	known := slices.Sorted(maps.Keys(p.seen))
	tipHeight, _ := canonicalIndex(view.tip.Block.Number)
	tipTime, _ := checkedEVMTimestampMS(view.tip.Block.Timestamp)
	readAnchors := false
	for _, height := range known {
		n, _ := canonicalIndex(height)
		if n > tipHeight {
			if stale {
				return empty, bootstrap.ErrBaselineTooOld
			}
			return empty, errors.New("NATIVE_HEAD_PROVIDER_DISAGREEMENT")
		}
		anchor := p.seen[height]
		anchorTime, _ := checkedEVMTimestampMS(anchor.Timestamp)
		if tipTime < anchorTime ||
			(tipHeight-n == 1 && view.tip.Block.ParentHash != anchor.Hash) ||
			(tipHeight == n && view.tip.Block.Hash != anchor.Hash) {
			return empty, errors.New("NATIVE_HEAD_PROVIDER_DISAGREEMENT")
		}
		if tipHeight != n {
			readAnchors = true
			if err = p.confirm(height, anchor.Hash); err != nil {
				return empty, err
			}
		}
	}
	if readAnchors {
		if err = p.confirm(view.tip.Block.Number, view.tip.Block.Hash); err != nil {
			return empty, err
		}
	}
	if !stale && p.firstStale != nil {
		selected := r.client
		r.client = p.firstStale
		err = p.confirm(view.tip.Block.Number, view.tip.Block.Hash)
		r.client = selected
		if err != nil {
			return empty, err
		}
	}
	if conflict := view.remember(p.seen); conflict != nil {
		return empty, conflict
	}
	if stale {
		if p.firstStale == nil {
			p.firstStale = r.client
		}
		return empty, bootstrap.ErrBaselineTooOld
	}
	return view, nil
}

// AvalancheFinalizedView retains the bounded header path observed beyond the
// settled execution block. The finalized descendant commits the settlement.
type AvalancheFinalizedView struct {
	Settled    domain.BlockRef
	Successors []domain.BlockRef
}

func (a *Adapter) ReadAvalancheFinalizedView(ctx context.Context) (AvalancheFinalizedView, error) {
	if a.Chain.Key != "evm:43114" || a.Chain.BlockIntegrity != ChainNativeCommitmentsV2 {
		return AvalancheFinalizedView{}, errors.New("SAE_SETTLEMENT_SCOPE")
	}
	limits, err := NativeRuntimeLimits(a.Chain)
	if err != nil {
		return AvalancheFinalizedView{}, err
	}
	probe := newNativeHeadProbe(limits, "finalized", a.OnlineMaxAgeMS)
	return readNativeProofByProvider(ctx, a, limits, func(reader *nativeProofReader) (AvalancheFinalizedView, error) {
		view, err := probe.selectView(reader, "finalized")
		if err != nil {
			return AvalancheFinalizedView{}, err
		}
		settled, err := blockReference(a.Chain.Key, view.settled)
		return AvalancheFinalizedView{Settled: settled, Successors: view.successors}, err
	})
}

func (a *Adapter) avalancheFinalizedHeader(ctx context.Context) (domain.BlockRef, error) {
	view, err := a.ReadAvalancheFinalizedView(ctx)
	return view.Settled, err
}

// QuoteHead reads latest and checks the published block at its fixed height.
// Native mode verifies both headers with one provider and one proof budget.
func (a *Adapter) QuoteHead(ctx context.Context, bank domain.BlockRef) (domain.BlockRef, error) {
	if a.Chain.BlockIntegrity == ChainNativeCommitmentsV2 {
		limits, err := NativeRuntimeLimits(a.Chain)
		if err != nil {
			return domain.BlockRef{}, err
		}
		probe := nativeHeadProbe{headersLeft: limits.MaxHeaders}
		var pinned *domain.BlockRef
		return readNativeProofByProvider(ctx, a, limits, func(reader *nativeProofReader) (domain.BlockRef, error) {
			probe.reader = reader
			read := func(tag string) (domain.BlockRef, error) {
				header, err := probe.header(tag)
				if err != nil {
					return domain.BlockRef{}, err
				}
				return blockReference(a.Chain.Key, header.Block)
			}
			if pinned == nil {
				head, err := read("latest")
				if err != nil {
					return domain.BlockRef{}, err
				}
				pinned = &head
			} else {
				observed, err := read(fmt.Sprintf("0x%x", pinned.Number))
				if err != nil {
					return domain.BlockRef{}, err
				}
				if observed != *pinned {
					return domain.BlockRef{}, errors.New("NATIVE_HEAD_PROVIDER_DISAGREEMENT")
				}
			}
			return checkQuoteHeadBank(*pinned, bank, read)
		})
	}
	read := func(tag string) (domain.BlockRef, error) { return a.Header(ctx, tag) }
	head, err := read("latest")
	if err != nil {
		return domain.BlockRef{}, err
	}
	return checkQuoteHeadBank(head, bank, read)
}

func checkQuoteHeadBank(head, bank domain.BlockRef, read func(string) (domain.BlockRef, error)) (domain.BlockRef, error) {
	if head.ChainKey != bank.ChainKey || head.Number < bank.Number || head.TimestampMS < bank.TimestampMS ||
		rpc.SameEVMHash(head.Hash, head.ParentHash) {
		return domain.BlockRef{}, errors.New("QUOTE_HEAD_BANK_MISMATCH")
	}
	confirmed := head
	if head.Number > bank.Number {
		if rpc.SameEVMHash(head.Hash, bank.Hash) ||
			(head.Number-bank.Number == 1) != rpc.SameEVMHash(head.ParentHash, bank.Hash) {
			return domain.BlockRef{}, errors.New("QUOTE_HEAD_BANK_MISMATCH")
		}
		var err error
		confirmed, err = read(fmt.Sprintf("0x%x", bank.Number))
		if err != nil {
			return domain.BlockRef{}, err
		}
	}
	if confirmed != bank {
		return domain.BlockRef{}, errors.New("QUOTE_HEAD_BANK_MISMATCH")
	}
	return head, nil
}
