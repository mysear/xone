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
	tip     ChainHeaderCommitment
	settled RawBlock
}

// Two verified observations at one height must agree, even when a server
// changes its answer between a tag and a subsequent numeric lookup.
func (v nativeHeadView) remember(seen map[string]string) error {
	for _, b := range []RawBlock{v.tip.Block, v.settled} {
		if hash, ok := seen[b.Number]; ok && hash != b.Hash {
			return errors.New("NATIVE_HEAD_PROVIDER_DISAGREEMENT")
		}
		seen[b.Number] = b.Hash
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
		settled, err := p.settledAncestor(tip)
		if err != nil {
			return view, err
		}
		view.settled = settled
		return view, check(settled)
	}
	return view, nil
}

func (p *nativeHeadProbe) settledAncestor(tip ChainHeaderCommitment) (RawBlock, error) {
	height, _ := canonicalIndex(tip.Block.Number)
	target := *tip.SettledHeight
	if height-target > p.reader.limits.MaxLookahead {
		return RawBlock{}, errors.New("NATIVE_HEAD_SETTLEMENT_LOOKAHEAD")
	}
	child := tip.Block
	for height > target {
		height--
		parent, err := p.header(fmt.Sprintf("0x%x", height))
		if err != nil {
			return RawBlock{}, err
		}
		if child.ParentHash != parent.Block.Hash {
			return RawBlock{}, errors.New("NATIVE_HEAD_SETTLEMENT_ANCESTRY")
		}
		child = parent.Block
	}
	return child, nil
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

// Only a verified but stale moving tip can trigger selection of another
// endpoint's tag. Never replace a signed/numeric target, an invalid proof or
// a future clock. Before returning a peer's view, confirm it on the
// original provider.
func (a *Adapter) selectNativeHead(r *nativeProofReader, tag string) (nativeHeadView, error) {
	var empty nativeHeadView
	probe := nativeHeadProbe{reader: r, headersLeft: r.limits.MaxHeaders, maxAgeMS: a.OnlineMaxAgeMS}
	if !movingHeadTag(tag) {
		probe.maxAgeMS = 0
	}
	view, err := probe.observe(tag)
	if err == nil {
		return view, nil
	}
	if err != bootstrap.ErrBaselineTooOld {
		return empty, err
	}

	seen := map[string]string{}
	if err := view.remember(seen); err != nil {
		return empty, err
	}
	primary := r.client
	defer func() { r.client = primary }()
	_, peers := a.Client.ProviderClients()
	for _, peer := range peers {
		if peer.URLs[0] == primary.URLs[0] {
			continue
		}
		err = r.bindProvider(peer, nil)
		if err == nil {
			view, err = probe.observe(tag)
		}
		if err == bootstrap.ErrBaselineTooOld {
			if err = view.remember(seen); err != nil {
				return empty, err
			}
			continue
		}
		if err != nil {
			switch rpc.Classify(err) {
			case rpc.RateLimited, rpc.Transient, rpc.Unavailable:
				continue
			}
			return empty, err
		}
		freshHeight, _ := canonicalIndex(view.tip.Block.Number)
		staleHeights := slices.Sorted(maps.Keys(seen))
		if err = view.remember(seen); err != nil {
			return empty, err
		}
		for _, height := range staleHeights {
			n, _ := canonicalIndex(height)
			if n > freshHeight {
				return empty, errors.New("NATIVE_HEAD_PROVIDER_DISAGREEMENT")
			}
			if err = probe.confirm(height, seen[height]); err != nil {
				return empty, err
			}
		}
		r.client = primary
		if err = probe.confirm(view.tip.Block.Number, view.tip.Block.Hash); err != nil {
			return empty, err
		}
		return view, nil
	}
	if err := r.ctx.Err(); err != nil {
		return empty, err
	}
	return empty, bootstrap.ErrBaselineTooOld
}

// A finalized Avalanche poll only needs the settled reference. Settlement
// staging independently verifies the full execution bodies before publishing.
func (a *Adapter) avalancheFinalizedHeader(ctx context.Context) (domain.BlockRef, error) {
	limits, err := NativeRuntimeLimits(a.Chain)
	if err != nil {
		return domain.BlockRef{}, err
	}
	reader, err := newNativeProofReader(ctx, a, limits)
	if err != nil {
		return domain.BlockRef{}, err
	}
	defer reader.cancel()
	view, err := a.selectNativeHead(reader, "finalized")
	if err != nil {
		return domain.BlockRef{}, err
	}
	return blockReference(a.Chain.Key, view.settled)
}

// QuoteHead reads latest and checks the published block at its fixed height.
// Native mode verifies both headers with one provider and one proof budget.
func (a *Adapter) QuoteHead(ctx context.Context, bank domain.BlockRef) (domain.BlockRef, error) {
	read := func(tag string) (domain.BlockRef, error) { return a.Header(ctx, tag) }
	if a.Chain.BlockIntegrity == ChainNativeCommitmentsV2 {
		limits, err := NativeRuntimeLimits(a.Chain)
		if err != nil {
			return domain.BlockRef{}, err
		}
		reader, err := newNativeProofReader(ctx, a, limits)
		if err != nil {
			return domain.BlockRef{}, err
		}
		defer reader.cancel()
		probe := nativeHeadProbe{reader: reader, headersLeft: limits.MaxHeaders}
		read = func(tag string) (domain.BlockRef, error) {
			header, err := probe.header(tag)
			if err != nil {
				return domain.BlockRef{}, err
			}
			return blockReference(a.Chain.Key, header.Block)
		}
	}
	head, err := read("latest")
	if err != nil {
		return domain.BlockRef{}, err
	}
	if head.ChainKey != bank.ChainKey || head.Number < bank.Number || head.TimestampMS < bank.TimestampMS {
		return domain.BlockRef{}, errors.New("QUOTE_HEAD_BANK_MISMATCH")
	}
	confirmed := head
	if head.Number > bank.Number {
		if head.Number-bank.Number == 1 && head.ParentHash != bank.Hash {
			return domain.BlockRef{}, errors.New("QUOTE_HEAD_BANK_MISMATCH")
		}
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
