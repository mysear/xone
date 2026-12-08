package evm

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"math/big"
	"testing"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/core/types"

	"xone/chain-parser-go/internal/domain"
)

func TestParliaOwnerEvidenceVerifiesSignedRotation(t *testing.T) {
	evidence, target := parliaTestOwnerEvidence(t)
	raw, err := EncodeParliaOwnerEvidence(evidence, MaxParliaOwnerEvidenceBytes)
	if err != nil {
		t.Fatal(err)
	}
	decoded, err := DecodeParliaOwnerEvidence(raw, len(raw))
	if err != nil {
		t.Fatal(err)
	}
	ctx := context.Background()
	proof, err := VerifyParliaOwnerEvidence(ctx, decoded, evidence.TrustRoot, target)
	if err != nil || proof.Anchor.Hash != evidence.Windows[1].AnchorHash || proof.FinalizedReference() != target {
		t.Fatalf("finalized reference %v, anchor %v, error %v", proof.FinalizedReference(), proof.Anchor.Hash, err)
	}

	otherParent := target
	otherParent.ParentHash = common.Hash{42}.Hex()
	if _, err := VerifyParliaOwnerEvidence(ctx, decoded, evidence.TrustRoot, otherParent); !errors.Is(err, errParliaOwnerEvidenceTarget) {
		t.Fatalf("changed parent: %v", err)
	}

	decoded.Windows = decoded.Windows[1:]
	if _, err := VerifyParliaOwnerEvidence(ctx, decoded, evidence.TrustRoot, target); !errors.Is(err, errParliaOwnerEvidenceRoot) {
		t.Fatalf("lineage without the root window: %v", err)
	}
	decoded.TrustRoot = decoded.Windows[0].AnchorHash
	if _, err := VerifyParliaOwnerEvidence(ctx, decoded, evidence.TrustRoot, target); !errors.Is(err, errParliaOwnerEvidenceRoot) {
		t.Fatalf("changed trust root: %v", err)
	}
}

func TestParliaOwnerEvidenceCodecBounds(t *testing.T) {
	root := common.Hash{1}
	evidence := ParliaOwnerEvidence{Version: 1, TrustRoot: root,
		Windows: []ParliaEvidenceWindow{{AnchorHash: root, Headers: []byte("headers\n")}}}
	raw, err := EncodeParliaOwnerEvidence(evidence, MaxParliaOwnerEvidenceBytes)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := EncodeParliaOwnerEvidence(evidence, len(raw)-1); !errors.Is(err, errParliaOwnerEvidenceBudget) {
		t.Fatalf("encoding byte cap: %v", err)
	}
	if _, err := DecodeParliaOwnerEvidence(raw, len(raw)-1); !errors.Is(err, errParliaOwnerEvidenceBudget) {
		t.Fatalf("decoding byte cap: %v", err)
	}
	for _, invalid := range [][]byte{
		bytes.Replace(raw, []byte(`"version":1`), []byte(`"version":1,"version":1`), 1),
		bytes.Replace(raw, []byte(`"headers":"aGVhZGVycwo="`), []byte(`"headers":[104]`), 1),
	} {
		if _, err := DecodeParliaOwnerEvidence(invalid, MaxParliaOwnerEvidenceBytes); !errors.Is(err, errParliaOwnerEvidenceEncoding) {
			t.Fatalf("invalid wire %s: %v", invalid, err)
		}
	}
	for i := 1; i <= MaxParliaOwnerEvidenceWindows; i++ {
		evidence.Windows = append(evidence.Windows, ParliaEvidenceWindow{AnchorHash: common.Hash{byte(i + 1)}, Headers: []byte("headers\n")})
	}
	raw, err = json.Marshal(evidence)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := DecodeParliaOwnerEvidence(raw, MaxParliaOwnerEvidenceBytes); !errors.Is(err, errParliaOwnerEvidenceBudget) {
		t.Fatalf("decoding window cap: %v", err)
	}
}

func parliaTestOwnerEvidence(t *testing.T) (ParliaOwnerEvidence, domain.BlockRef) {
	t.Helper()
	initial, initialSigners := parliaTestCommittee(t, 1)
	rotated, rotatedSigners := parliaTestCommittee(t, 4)
	votes := map[uint64][2]uint64{
		2003: {2000, 2001}, // Finalize the nominated epoch using the initial committee.
		2006: {2001, 2005}, // Activate the new committee after its delay.
		3002: {2005, 3001},
		3003: {3001, 3002}, // Both windows finalize 3001.
		3004: {3002, 3003}, // The successor extends finality to 3002.
	}
	hashes := make(map[uint64]common.Hash)
	var previousBytes, nextBytes bytes.Buffer
	var target domain.BlockRef
	parent := common.Hash{9}
	for height := uint64(1000); height <= 3004; height++ {
		extra := make([]byte, parliaVanity)
		if height%parliaEpoch == 0 {
			committee := rotated
			if height == 1000 {
				committee = initial
			}
			extra = append(extra, byte(len(committee.keys)))
			for i, key := range committee.keys {
				address := common.Address{byte(i + 1)}
				compressed := key.Serialize()
				extra = append(extra, address[:]...)
				extra = append(extra, compressed[:]...)
			}
			extra = append(extra, byte(committee.turn))
		}
		if vote, ok := votes[height]; ok {
			signers := rotatedSigners
			if height == 2003 {
				signers = initialSigners
			}
			source, dest := vote[0], vote[1]
			extra = append(extra, parliaTestVote(t, &parliaVoteData{source, hashes[source], dest, hashes[dest]}, 3, signers)...)
		}
		header := types.Header{
			ParentHash: parent, UncleHash: types.EmptyUncleHash, Root: common.Hash{42},
			TxHash: types.EmptyTxsHash, ReceiptHash: types.EmptyReceiptsHash, Difficulty: big.NewInt(1),
			Number: new(big.Int).SetUint64(height), GasLimit: 30_000_000, Time: parliaFermiTime + height,
			Extra: append(extra, make([]byte, parliaSeal)...),
		}
		parent = header.Hash()
		hashes[height] = parent
		line, err := header.MarshalJSON()
		if err != nil {
			t.Fatal(err)
		}
		if height <= 3003 {
			previousBytes.Write(line)
			previousBytes.WriteByte('\n')
		}
		if height >= 2000 {
			nextBytes.Write(line)
			nextBytes.WriteByte('\n')
		}
		if height == 3002 {
			target = domain.BlockRef{ChainKey: "evm:56", Number: height, Hash: parent.Hex(),
				ParentHash: header.ParentHash.Hex(), TimestampMS: header.Time * 1000}
		}
	}
	return ParliaOwnerEvidence{Version: 1, TrustRoot: hashes[1000], Windows: []ParliaEvidenceWindow{
		{AnchorHash: hashes[1000], Headers: previousBytes.Bytes()},
		{AnchorHash: hashes[2000], Headers: nextBytes.Bytes()},
	}}, target
}
