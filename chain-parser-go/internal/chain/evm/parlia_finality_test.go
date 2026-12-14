package evm

import (
	"strings"
	"testing"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/crypto"
	"github.com/ethereum/go-ethereum/rlp"
	bls "github.com/protolambda/bls12-381-util"

	"xone/chain-parser-go/internal/domain"
)

func parliaTestCommittee(t *testing.T, start byte) (parliaCommittee, []*bls.SecretKey) {
	t.Helper()
	var encoded []byte
	encoded = append(encoded, 3)
	signers := make([]*bls.SecretKey, 3)
	for i := 2; i >= 0; i-- {
		address := common.Address{byte(i + 1)}
		var seed [32]byte
		seed[31] = start + byte(i)
		key := new(bls.SecretKey)
		if err := key.Deserialize(&seed); err != nil {
			t.Fatal(err)
		}
		pub, err := bls.SkToPk(key)
		if err != nil {
			t.Fatal(err)
		}
		compressed := pub.Serialize()
		encoded = append(encoded, address[:]...)
		encoded = append(encoded, compressed[:]...)
		signers[i] = key
	}
	committee, remainder, err := readParliaCommittee(append(encoded, 2))
	if err != nil || len(remainder) != 0 {
		t.Fatalf("committee: %v, extra %x", err, remainder)
	}
	return committee, signers
}

func TestParliaFinalizedAncestorBounds(t *testing.T) {
	window := ParliaWindow{
		Anchor:     ParliaBlock{Height: 1000},
		Finalized:  ParliaBlock{Height: 1003},
		references: make(map[uint64]domain.BlockRef),
	}
	for _, height := range []uint64{999, 1000, 1001, 1003, 1004} {
		window.references[height] = domain.BlockRef{
			ChainKey: "evm:56", Number: height, TimestampMS: height * 1000,
			Hash: common.Hash{byte(height)}.Hex(), ParentHash: common.Hash{byte(height - 1)}.Hex(),
		}
	}
	for _, height := range []uint64{1000, 1001, 1003} {
		if ref, ok := window.FinalizedAncestor(height); !ok || ref != window.references[height] {
			t.Fatalf("missing finalized header at %d: %+v", height, ref)
		}
	}
	for _, height := range []uint64{999, 1002, 1004} {
		if ref, ok := window.FinalizedAncestor(height); ok || ref != (domain.BlockRef{}) {
			t.Fatalf("unexpected header at %d: %+v", height, ref)
		}
	}
}

func TestParliaAnchorRotationPreservesFinality(t *testing.T) {
	oldAnchor := ParliaBlock{Height: 1000, Hash: common.Hash{1}}
	newAnchor := ParliaBlock{Height: 2000, Hash: common.Hash{2}}
	floor := ParliaBlock{Height: 3001, Hash: common.Hash{3}}
	anchorRef := domain.BlockRef{ChainKey: "evm:56", Number: newAnchor.Height, Hash: newAnchor.Hash.Hex()}
	floorRef := domain.BlockRef{ChainKey: "evm:56", Number: floor.Height, Hash: floor.Hash.Hex(), ParentHash: common.Hash{4}.Hex()}
	old := ParliaWindow{Anchor: oldAnchor, Finalized: floor,
		references: map[uint64]domain.BlockRef{newAnchor.Height: anchorRef, floor.Height: floorRef}}
	next := ParliaWindow{Anchor: newAnchor, Finalized: ParliaBlock{Height: 3002, Hash: common.Hash{5}},
		references: map[uint64]domain.BlockRef{floor.Height: floorRef}}
	if err := ValidateParliaAnchorRotation(old, next); err != nil {
		t.Fatal(err)
	}
	for _, change := range []struct {
		name string
		edit func(*ParliaWindow)
		want string
	}{
		{"same anchor", func(w *ParliaWindow) { w.Anchor = oldAnchor }, "PARLIA_ROTATION_ANCHOR_NOT_FINALIZED"},
		{"unrecognized anchor", func(w *ParliaWindow) { w.Anchor.Hash = common.Hash{9} }, "PARLIA_ROTATION_ANCHOR_NOT_FINALIZED"},
		{"reduced finality", func(w *ParliaWindow) { w.Finalized.Height = floor.Height - 1 }, "PARLIA_ROTATION_FINALITY_CONFLICT"},
		{"changed floor", func(w *ParliaWindow) {
			conflict := floorRef
			conflict.ParentHash = common.Hash{9}.Hex()
			w.references = map[uint64]domain.BlockRef{floor.Height: conflict}
		}, "PARLIA_ROTATION_FINALITY_CONFLICT"},
	} {
		t.Run(change.name, func(t *testing.T) {
			candidate := next
			change.edit(&candidate)
			if err := ValidateParliaAnchorRotation(old, candidate); err == nil || err.Error() != change.want {
				t.Fatalf("got %v, want %s", err, change.want)
			}
		})
	}
}

func parliaTestVote(t *testing.T, data *parliaVoteData, mask uint64, signers []*bls.SecretKey) []byte {
	t.Helper()
	encoded, err := rlp.EncodeToBytes(data)
	if err != nil {
		t.Fatal(err)
	}
	digest := crypto.Keccak256(encoded)
	var signatures []*bls.Signature
	for index, key := range signers {
		if mask&(1<<index) != 0 {
			signatures = append(signatures, bls.Sign(key, digest))
		}
	}
	aggregate, err := bls.Aggregate(signatures)
	if err != nil {
		t.Fatal(err)
	}
	encoded, err = rlp.EncodeToBytes(parliaAttestation{Mask: mask, Signature: aggregate.Serialize(), Data: data})
	if err != nil {
		t.Fatal(err)
	}
	return encoded
}

func TestParliaVotesRequireFinalizedRotationAndBoundAncestorQuorum(t *testing.T) {
	initial, oldSigners := parliaTestCommittee(t, 1)
	rotated, newSigners := parliaTestCommittee(t, 4)
	nomination := uint64(2000)
	source := ParliaBlock{Height: 2003, Hash: common.Hash{3}}
	target := ParliaBlock{Height: 2004, Hash: common.Hash{4}}
	data := &parliaVoteData{source.Height, source.Hash, target.Height, target.Hash}
	ancestor := map[uint64]common.Hash{source.Height: source.Hash, target.Height: target.Hash}
	for _, tt := range []struct {
		name      string
		vote      []byte
		finalized uint64
		want      string
	}{
		{"unfinalized nomination", parliaTestVote(t, data, 3, newSigners), nomination - 1, "PARLIA_NOMINATION_UNFINALIZED"},
		{"insufficient quorum", parliaTestVote(t, data, 1, newSigners), nomination, "PARLIA_VOTE_QUORUM"},
		{"old committee past rotation", parliaTestVote(t, data, 3, oldSigners), nomination, "PARLIA_VOTE_SIGNATURE"},
		{"out of range voter bit", parliaTestVote(t, data, 11, newSigners), nomination, "PARLIA_VOTE_QUORUM"},
		{"wrong target hash", parliaTestVote(t, &parliaVoteData{source.Height, source.Hash, target.Height, common.Hash{9}}, 3, newSigners), nomination, "PARLIA_VOTE_ANCESTRY"},
		{"finalized nomination", parliaTestVote(t, data, 3, newSigners), nomination, ""},
	} {
		t.Run(tt.name, func(t *testing.T) {
			report := ParliaWindow{Justified: source, Finalized: ParliaBlock{Height: tt.finalized}, Votes: 1}
			active, pending := initial, rotated
			err := advanceParliaVotes(&report, ancestor, &active, &pending, tt.vote, target.Height+1, nomination, nomination)
			if tt.want != "" {
				if err == nil || !strings.Contains(err.Error(), tt.want) {
					t.Fatalf("got %v, want %s", err, tt.want)
				}
				return
			}
			if err != nil || report.Justified != target || report.Finalized != source || report.Votes != 2 || pending.keys != nil {
				t.Fatalf("unexpected rotation result %+v, err %v", report, err)
			}
		})
	}
}
