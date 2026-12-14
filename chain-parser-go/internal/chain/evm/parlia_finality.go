package evm

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math/bits"
	"sort"

	"xone/chain-parser-go/internal/domain"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/core/types"
	"github.com/ethereum/go-ethereum/crypto"
	"github.com/ethereum/go-ethereum/rlp"
	bls "github.com/protolambda/bls12-381-util"
)

const (
	parliaFermiTime        = 1768357800
	parliaEpoch            = 1000
	parliaVanity           = 32
	parliaSeal             = 65
	parliaValidator        = common.AddressLength + 48
	MaxParliaWindowHeaders = 4096
	MaxParliaHeaderBytes   = 64 << 10
	MaxParliaProofBytes    = MaxParliaWindowHeaders * MaxParliaHeaderBytes
)

type parliaCommittee struct {
	keys []*bls.Pubkey
	turn uint64
}

type parliaVoteData struct {
	SourceHeight uint64
	SourceHash   common.Hash
	TargetHeight uint64
	TargetHash   common.Hash
}

type parliaAttestation struct {
	Mask      uint64
	Signature [96]byte
	Data      *parliaVoteData `rlp:"nil"`
	Extra     []byte
}

type ParliaBlock struct {
	Height uint64      `json:"height"`
	Hash   common.Hash `json:"hash"`
}

type ParliaWindow struct {
	Anchor     ParliaBlock `json:"anchor"`
	Justified  ParliaBlock `json:"justified"`
	Finalized  ParliaBlock `json:"finalized"`
	Tip        ParliaBlock `json:"tip"`
	Votes      int         `json:"verified_votes"`
	references map[uint64]domain.BlockRef
}

// CoversFinalized reports whether the verified committee window finalizes the
// exact BSC block, including ancestors from the pinned anchor forward.
func (window ParliaWindow) CoversFinalized(height uint64, hash common.Hash) bool {
	return hash != (common.Hash{}) && height <= window.Finalized.Height && window.references[height].Hash == hash.Hex()
}

func (window ParliaWindow) FinalizedReference() domain.BlockRef {
	return window.references[window.Finalized.Height]
}

// FinalizedAncestor returns a verified header from the anchor through the
// finalized block. Later headers in the vote window are not yet finalized.
func (window ParliaWindow) FinalizedAncestor(height uint64) (domain.BlockRef, bool) {
	if height < window.Anchor.Height || height > window.Finalized.Height {
		return domain.BlockRef{}, false
	}
	ref, ok := window.references[height]
	return ref, ok
}

func (window ParliaWindow) CoversFinalizedReference(block domain.BlockRef) bool {
	return block.ChainKey == "evm:56" && block.Number <= window.Finalized.Height && window.references[block.Number] == block
}

// ValidateParliaAnchorRotation links two signature-verified windows. The old
// window must finalize the new anchor, and the new window must preserve the
// full block reference at the old finality floor.
func ValidateParliaAnchorRotation(previous, next ParliaWindow) error {
	if next.Anchor.Height <= previous.Anchor.Height || !previous.CoversFinalized(next.Anchor.Height, next.Anchor.Hash) {
		return errors.New("PARLIA_ROTATION_ANCHOR_NOT_FINALIZED")
	}
	if !next.CoversFinalizedReference(previous.FinalizedReference()) {
		return errors.New("PARLIA_ROTATION_FINALITY_CONFLICT")
	}
	return nil
}

func readParliaCommittee(extra []byte) (parliaCommittee, []byte, error) {
	var committee parliaCommittee
	if len(extra) < 2 {
		return committee, nil, errors.New("PARLIA_COMMITTEE_MISSING")
	}
	count := int(extra[0])
	end := 1 + count*parliaValidator
	if count == 0 || count > 64 || len(extra) <= end || extra[end] == 0 {
		return committee, nil, errors.New("PARLIA_COMMITTEE_LAYOUT")
	}
	rows := make([][]byte, count)
	for index := range rows {
		start := 1 + index*parliaValidator
		rows[index] = extra[start : start+parliaValidator]
	}
	sort.Slice(rows, func(i, j int) bool {
		return bytes.Compare(rows[i][:common.AddressLength], rows[j][:common.AddressLength]) < 0
	})
	committee.turn = uint64(extra[end])
	committee.keys = make([]*bls.Pubkey, count)
	if committee.transitionDelay() >= parliaEpoch {
		return parliaCommittee{}, nil, errors.New("PARLIA_COMMITTEE_TURN_LENGTH")
	}
	seenKeys := make(map[[48]byte]bool, count)
	for index, row := range rows {
		if index > 0 && bytes.Equal(row[:common.AddressLength], rows[index-1][:common.AddressLength]) {
			return parliaCommittee{}, nil, errors.New("PARLIA_COMMITTEE_DUPLICATE_VALIDATOR")
		}
		encoded := [48]byte(row[common.AddressLength:])
		key := new(bls.Pubkey)
		if encoded == ([48]byte{0xc0}) || seenKeys[encoded] || key.Deserialize(&encoded) != nil {
			return parliaCommittee{}, nil, errors.New("PARLIA_COMMITTEE_INVALID_KEY")
		}
		seenKeys[encoded] = true
		committee.keys[index] = key
	}
	return committee, extra[end+1:], nil
}

func (committee parliaCommittee) transitionDelay() uint64 {
	return (uint64(len(committee.keys))/2+1)*committee.turn - 1
}

func (committee parliaCommittee) verify(vote parliaAttestation) error {
	count := bits.OnesCount64(vote.Mask)
	if vote.Mask>>len(committee.keys) != 0 || count < (2*len(committee.keys)+2)/3 {
		return errors.New("PARLIA_VOTE_QUORUM")
	}
	voters := make([]*bls.Pubkey, 0, count)
	for index, key := range committee.keys {
		if vote.Mask&(1<<index) != 0 {
			voters = append(voters, key)
		}
	}
	data, err := rlp.EncodeToBytes(vote.Data)
	if err != nil {
		return err
	}
	var signature bls.Signature
	if vote.Signature == ([96]byte{0xc0}) || signature.Deserialize(&vote.Signature) != nil ||
		!bls.FastAggregateVerify(voters, crypto.Keccak256(data), &signature) {
		return errors.New("PARLIA_VOTE_SIGNATURE")
	}
	return nil
}

// VerifyParliaWindow checks the Fermi-era BSC fast-finality attestations in a
// contiguous NDJSON header window starting at an independently trusted epoch
// header. It follows validator votes and applies rotations only after the
// prior committee has finalized the nomination header.
func VerifyParliaWindow(ctx context.Context, input io.Reader, anchor common.Hash) (ParliaWindow, error) {
	var report ParliaWindow
	if anchor == (common.Hash{}) {
		return report, errors.New("PARLIA_TRUSTED_ANCHOR_REQUIRED")
	}
	var active, pending parliaCommittee
	var bootstrapUntil, nomination uint64
	ancestor := make(map[uint64]common.Hash)
	refs := make(map[uint64]domain.BlockRef)
	lines := bufio.NewScanner(input)
	lines.Buffer(make([]byte, 4096), MaxParliaHeaderBytes)
	for lines.Scan() {
		if len(ancestor) == MaxParliaWindowHeaders {
			return ParliaWindow{}, errors.New("PARLIA_WINDOW_BUDGET")
		}
		commitment, err := VerifyChainHeaderJSON(ctx, "evm:56", lines.Bytes())
		if err != nil {
			return ParliaWindow{}, err
		}
		var header types.Header
		if err := json.Unmarshal(lines.Bytes(), &header); err != nil {
			return ParliaWindow{}, err
		}
		height := header.Number.Uint64()
		hash := common.HexToHash(commitment.Block.Hash)
		if header.Time < parliaFermiTime || height < parliaEpoch || height > ^uint64(0)-MaxParliaWindowHeaders ||
			len(header.Extra) < parliaVanity+parliaSeal {
			return ParliaWindow{}, errors.New("PARLIA_FERMI_HEADER_REQUIRED")
		}
		extra := header.Extra[parliaVanity : len(header.Extra)-parliaSeal]
		if len(ancestor) == 0 {
			if hash != anchor || height%parliaEpoch != 0 {
				return ParliaWindow{}, errors.New("PARLIA_ANCHOR_MISMATCH")
			}
			active, _, err = readParliaCommittee(extra)
			if err != nil {
				return ParliaWindow{}, err
			}
			// The anchor supplies the incoming committee. Begin checking votes
			// after the bootstrap epoch, when these keys have taken effect.
			bootstrapUntil = height + parliaEpoch
			report.Anchor = ParliaBlock{Height: height, Hash: hash}
		} else {
			if height != report.Tip.Height+1 || header.ParentHash != report.Tip.Hash {
				return ParliaWindow{}, fmt.Errorf("PARLIA_HEADER_ANCESTRY at %d", height)
			}
			if height%parliaEpoch == 0 {
				if pending.keys != nil {
					return ParliaWindow{}, errors.New("PARLIA_PREVIOUS_ROTATION_UNVERIFIED")
				}
				pending, extra, err = readParliaCommittee(extra)
				if err != nil {
					return ParliaWindow{}, err
				}
				nomination = height
			}
			if err := advanceParliaVotes(&report, ancestor, &active, &pending, extra, height, bootstrapUntil, nomination); err != nil {
				return ParliaWindow{}, fmt.Errorf("at %d: %w", height, err)
			}
		}
		ancestor[height] = hash
		ref, err := blockReference("evm:56", commitment.Block)
		if err != nil {
			return ParliaWindow{}, err
		}
		refs[height] = ref
		report.Tip = ParliaBlock{Height: height, Hash: hash}
	}
	if err := lines.Err(); err != nil {
		return ParliaWindow{}, err
	}
	if report.Finalized.Height <= report.Anchor.Height {
		return ParliaWindow{}, errors.New("PARLIA_WINDOW_NOT_FINALIZED")
	}
	report.references = refs
	return report, nil
}

func advanceParliaVotes(report *ParliaWindow, ancestor map[uint64]common.Hash, active, pending *parliaCommittee,
	extra []byte, height, bootstrapUntil, nomination uint64) error {
	if len(extra) == 0 || height <= bootstrapUntil {
		return nil
	}
	var vote parliaAttestation
	if err := rlp.DecodeBytes(extra, &vote); err != nil || vote.Data == nil || len(vote.Extra) > 256 {
		return errors.New("PARLIA_VOTE_LAYOUT")
	}
	data := vote.Data
	if data.SourceHeight >= data.TargetHeight || data.TargetHeight >= height || height-data.TargetHeight > 3 {
		return errors.New("PARLIA_VOTE_POSITIONS")
	}
	if data.TargetHeight <= bootstrapUntil {
		return nil
	}
	if ancestor[data.SourceHeight] != data.SourceHash || ancestor[data.TargetHeight] != data.TargetHash ||
		data.SourceHash == (common.Hash{}) || data.TargetHash == (common.Hash{}) ||
		(report.Votes > 0 && report.Justified != (ParliaBlock{Height: data.SourceHeight, Hash: data.SourceHash})) {
		return errors.New("PARLIA_VOTE_ANCESTRY")
	}
	if pending.keys != nil && data.TargetHeight-1 >= nomination+active.transitionDelay() {
		if report.Finalized.Height < nomination {
			return errors.New("PARLIA_NOMINATION_UNFINALIZED")
		}
		*active, *pending = *pending, parliaCommittee{}
	}
	if err := active.verify(vote); err != nil {
		return err
	}
	report.Votes++
	report.Justified = ParliaBlock{Height: data.TargetHeight, Hash: data.TargetHash}
	if data.SourceHeight+1 == data.TargetHeight {
		report.Finalized = ParliaBlock{Height: data.SourceHeight, Hash: data.SourceHash}
	}
	return nil
}
