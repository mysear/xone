package evm

import (
	"context"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"math/big"
	"strings"
	"testing"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/core/types"
	"github.com/ethereum/go-ethereum/crypto"
	"github.com/ethereum/go-ethereum/ethdb/memorydb"
	"github.com/ethereum/go-ethereum/trie"
)

var avalancheContradictoryStorageAccounts = map[string]bool{
	"0xb97ef9ef8734c71904d8002f8b6bc66dd9c48a6e": true,
	"0xd446eb1660f766d533beceef890df7a69d26f7d1": true,
	"0xfae3f424a0a47706811521e3ee268f00cfb5c45e": true,
	"0xb31f66aa3c1e785363f0875a1b74e27b85fd66c7": true,
}

func loadAvalancheUnpartitionedHistory(t *testing.T) (ExecutionStateAnchor, []contractFixtureAccount) {
	t.Helper()
	const targetHeight = 99656725
	const settlingHeight = 99656733
	const targetHash = "0xd74992fbca1e3d6002624cee1efbbb52f275e54687c6a03a9938ac496b512190"
	const settledRoot = "0x73086b04cd3638862deefcd487d680bc60f87a1d7ccfca54978b0f872e0d549c"
	capture := loadAvalancheHistoricalCapture(t, "../../../test/fixtures/native-state-proof/testdata/avalanche-99656725.json.gz")
	var parent string
	var settling ChainHeaderCommitment
	for height := targetHeight; height <= settlingHeight; height++ {
		raw := capture.result(t, fmt.Sprint(height))
		header, err := VerifyChainHeaderJSON(context.Background(), "evm:43114", raw)
		if err != nil || header.Block.Number != fmt.Sprintf("0x%x", height) ||
			(height == targetHeight && header.Block.Hash != targetHash) ||
			(height > targetHeight && header.Block.ParentHash != parent) {
			t.Fatal("public successor header", height, err)
		}
		parent, settling = header.Block.Hash, header
	}
	if settling.SettledHeight == nil || *settling.SettledHeight != targetHeight || settling.StateRoot != settledRoot {
		t.Fatal("public settlement anchor", settling)
	}
	anchor := ExecutionStateAnchor{
		AccountEncodingID: "coreth-account-held-xchain-rlp/v1", Height: targetHeight, BlockHash: targetHash,
		StateRoot: settledRoot, SettlingHeight: settlingHeight, SettlingHash: settling.Block.Hash,
		Authority: "hashed-native-successor-chain/public-fixture",
	}
	var accounts []contractFixtureAccount
	for address := range capture {
		if !receiptHex(address, 20) {
			continue
		}
		raw := capture.result(t, address)
		var account struct{ Address string }
		if err := json.Unmarshal(raw, &account); err != nil || account.Address != address {
			t.Fatal("public account identity", address, err)
		}
		accounts = append(accounts, contractFixtureAccount{Address: address, Proof: raw})
	}
	return anchor, accounts
}

func TestPublicAvalancheAbsenceCompatibilityKeepsStorageContradictionsClosed(t *testing.T) {
	anchor, accounts := loadAvalancheUnpartitionedHistory(t)
	absent := map[string]bool{
		"0x000000000000000000000000000000000000cafe": true,
		"0xfdea03dbcbeaa743f7f0cb1ae0d1c6677b88852d": true,
	}
	accepted, rejected, absentCount := 0, 0, 0
	for _, dep := range accounts {
		t.Run(dep.Address, func(t *testing.T) {
			result, err := VerifyExecutionAccountProof(context.Background(), anchor, dep.Proof, 64<<20)
			if avalancheContradictoryStorageAccounts[dep.Address] {
				if err == nil || err.Error() != "STATE_STORAGE_VALUE_MISMATCH" {
					t.Fatal("real nonzero RPC claim versus absence-path contradiction was released", err)
				}
				var proof emptyStateProof
				if err = json.Unmarshal(dep.Proof, &proof); err != nil {
					t.Fatal(err)
				}
				accountOnly := proof
				accountOnly.StorageProof = []emptyStateSlot{}
				actual, err := verifySyntheticState(t, anchor, accountOnly)
				if err != nil || !actual.Exists || actual.StorageRoot == types.EmptyRootHash.Hex() {
					t.Fatal("contradiction must retain a valid nonempty account/storage root", err, actual)
				}
				contradictions := 0
				for _, slot := range proof.StorageProof {
					n, ok := new(big.Int).SetString(strings.TrimPrefix(slot.Value, "0x"), 16)
					if !ok {
						t.Fatal("bad public quantity")
					}
					if n.Sign() == 0 {
						continue
					}
					db := memorydb.New()
					for _, node := range slot.Proof {
						b, err := hex.DecodeString(strings.TrimPrefix(node, "0x"))
						if err != nil {
							t.Fatal(err)
						}
						if err = db.Put(crypto.Keccak256(b), b); err != nil {
							t.Fatal(err)
						}
					}
					key, err := storageProofKey(slot.Key)
					if err != nil {
						t.Fatal(err)
					}
					leaf, why := trie.VerifyProof(common.HexToHash(actual.StorageRoot), crypto.Keccak256(key), db)
					db.Close()
					if why == nil && leaf == nil {
						contradictions++
					}
				}
				if contradictions == 0 {
					t.Fatal("public nonzero-claim/absence-path control disappeared")
				}
				rejected++
				return
			}
			if err != nil {
				t.Fatal("public account proof rejected", err)
			}
			if absent[dep.Address] {
				absentCount++
				if result.Exists || result.Nonce != 0 || result.Balance != "0x0" || result.CodeHash != types.EmptyCodeHash.Hex() || result.StorageRoot != types.EmptyRootHash.Hex() {
					t.Fatal("public absence not normalized", result)
				}
				if dep.Address == "0xfdea03dbcbeaa743f7f0cb1ae0d1c6677b88852d" && len(result.StorageValues) != 2 {
					t.Fatal("public absent account's two zero slots lost")
				}
			} else if !result.Exists {
				t.Fatal("public present account changed to absent")
			}
			accepted++
		})
	}
	if accepted != 7 || rejected != 4 || absentCount != 2 {
		t.Fatalf("unexpected public proof coverage: accepted=%d rejected=%d absent=%d", accepted, rejected, absentCount)
	}
}
