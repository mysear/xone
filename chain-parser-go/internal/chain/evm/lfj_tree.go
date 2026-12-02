package evm

import (
	"context"
	"encoding/binary"
	"errors"
	"fmt"
	"math/bits"

	"github.com/ethereum/go-ethereum/crypto"
	"golang.org/x/sync/errgroup"

	"xone/chain-parser-go/internal/domain"
)

const lfjTreeLastID = 0xffffff
const lfjBinReadWorkers = 8
const lfjBinsPerMulticall = 16

// The pinned V2.1 implementation stores TreeUint24 in slots 8 through 10.
// Read its indexes first so independent bin reads can share a multicall.
func (a *Adapter) readLfjIndexedBins(ctx context.Context, reader pinnedMulticallReader, limit int) ([]domain.LfjBin, error) {
	root, err := a.readLfjStorageWord(ctx, reader.pool, "0x8", reader.anchor)
	if err != nil {
		return nil, err
	}
	prefixes, err := appendLfjTreeChildren(nil, 0, root, limit)
	if err != nil {
		return nil, err
	}
	for _, slot := range []uint64{9, 10} {
		indexes := make([][]byte, len(prefixes))
		group, requests := errgroup.WithContext(ctx)
		group.SetLimit(lfjBinReadWorkers)
		for i, prefix := range prefixes {
			group.Go(func() error {
				var err error
				indexes[i], err = a.readLfjStorageWord(requests, reader.pool, lfjTreeMappingKey(prefix, slot), reader.anchor)
				return err
			})
		}
		if err := group.Wait(); err != nil {
			return nil, err
		}
		var children []uint32
		for i, bitmap := range indexes {
			before := len(children)
			children, err = appendLfjTreeChildren(children, prefixes[i], bitmap, limit)
			if err != nil {
				return nil, err
			}
			if len(children) == before {
				return nil, errors.New("LFJ_BIN_TREE_EMPTY_CHILD")
			}
		}
		prefixes = children
	}

	linkSelector := singletonSelector("getNextNonEmptyBin(bool,uint24)")[2:]
	link := func(reverse, id uint32) multicallView {
		return multicallView{data: fmt.Sprintf("%s%064x%064x", linkSelector, reverse, id), words: 1}
	}
	edges, err := reader.read(ctx, []multicallView{link(0, 0), link(1, lfjTreeLastID)}, "LFJ_BIN_MULTICALL")
	if err != nil {
		return nil, err
	}
	var first uint32
	last := uint32(lfjTreeLastID)
	if len(prefixes) > 0 {
		first, last = prefixes[0], prefixes[len(prefixes)-1]
		if first == 0 || last == lfjTreeLastID {
			return nil, errors.New("LFJ_BIN_TREE_BOUNDARY")
		}
	}
	if !lfjLinkMatches(edges[0], first) || !lfjLinkMatches(edges[1], last) {
		return nil, errors.New("LFJ_BIN_TREE_BOUNDARY")
	}

	binSelector := singletonSelector("getBin(uint24)")[2:]
	supplySelector := singletonSelector("totalSupply(uint256)")[2:]
	bins := make([]domain.LfjBin, len(prefixes))
	group, requests := errgroup.WithContext(ctx)
	group.SetLimit(lfjBinReadWorkers)
	for start := 0; start < len(prefixes); start += lfjBinsPerMulticall {
		end := min(start+lfjBinsPerMulticall, len(prefixes))
		group.Go(func() error {
			calls := make([]multicallView, 0, 3*(end-start))
			// A positive supply establishes membership for this pinned
			// implementation. Reverse links rule out omissions in gaps.
			gaps := make([]bool, end-start)
			for j, id := range prefixes[start:end] {
				word := fmt.Sprintf("%064x", id)
				i := start + j
				gaps[j] = i > 0 && id != prefixes[i-1]+1
				if gaps[j] {
					calls = append(calls, link(1, id))
				}
				calls = append(calls, multicallView{data: binSelector + word, words: 2},
					multicallView{data: supplySelector + word, words: 1})
			}
			values, err := reader.read(requests, calls, "LFJ_BIN_MULTICALL")
			if err != nil {
				return err
			}
			offset := 0
			for j, id := range prefixes[start:end] {
				i := start + j
				if gaps[j] {
					if !lfjLinkMatches(values[offset], prefixes[i-1]) {
						return errors.New("LFJ_TREE_REVERSE_LINK")
					}
					offset++
				}
				bins[i], err = lfjBinFromWords(id, values[offset], values[offset+1])
				if err != nil {
					return err
				}
				if bins[i].TotalShares == "0" {
					return errors.New("LFJ_BIN_SET")
				}
				offset += 2
			}
			return nil
		})
	}
	if err := group.Wait(); err != nil {
		return nil, err
	}
	return bins, nil
}

func lfjTreeMappingKey(prefix uint32, slot uint64) string {
	var key [64]byte
	binary.BigEndian.PutUint32(key[28:32], prefix)
	binary.BigEndian.PutUint64(key[56:], slot)
	return crypto.Keccak256Hash(key[:]).Hex()
}

func appendLfjTreeChildren(children []uint32, prefix uint32, bitmap []byte, limit int) ([]uint32, error) {
	for i := 0; i < len(bitmap); i++ {
		word := bitmap[len(bitmap)-1-i]
		for word != 0 {
			if len(children) >= limit {
				return nil, errors.New("LFJ_TREE_BUDGET_OR_ORDER")
			}
			children = append(children, prefix<<8|uint32(i*8+bits.TrailingZeros8(word)))
			word &= word - 1
		}
	}
	return children, nil
}

func lfjLinkMatches(raw []byte, id uint32) bool {
	link, err := wordUint(raw, 24)
	return err == nil && link.Uint64() == uint64(id)
}

func lfjBinFromWords(id uint32, reserves, supply []byte) (domain.LfjBin, error) {
	x, err := wordUint(reserves[:32], 128)
	if err != nil {
		return domain.LfjBin{}, err
	}
	y, err := wordUint(reserves[32:], 128)
	if err != nil {
		return domain.LfjBin{}, err
	}
	shares, err := wordUint(supply, 256)
	if err != nil {
		return domain.LfjBin{}, err
	}
	return domain.LfjBin{ID: id, Reserve0: domain.Amount(x.String()), Reserve1: domain.Amount(y.String()), TotalShares: domain.Amount(shares.String())}, nil
}
