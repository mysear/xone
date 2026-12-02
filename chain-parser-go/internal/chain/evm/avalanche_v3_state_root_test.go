package evm

import (
	"context"
	"encoding/json"
	"math/big"
	"strings"
	"testing"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/common/hexutil"
	"github.com/ethereum/go-ethereum/core/rawdb"
	"github.com/ethereum/go-ethereum/core/types"
	"github.com/ethereum/go-ethereum/crypto"
	"github.com/ethereum/go-ethereum/ethdb"
	"github.com/ethereum/go-ethereum/params"
	"github.com/ethereum/go-ethereum/rlp"
	"github.com/ethereum/go-ethereum/trie"
	"github.com/ethereum/go-ethereum/triedb"
)

type avalancheReplayWitness struct {
	parentRoot common.Hash
	targetRoot common.Hash
	prestate   map[common.Address]minedEVMAccount
	absent     map[common.Address]bool
	before     map[common.Address]VerifiedContractAccountCommitment
	after      map[common.Address]VerifiedContractAccountCommitment
	disk       ethdb.Database
}

func newAvalancheReplayWitness(t *testing.T, parent, target ExecutionStateAnchor, count int) *avalancheReplayWitness {
	t.Helper()
	disk := rawdb.NewMemoryDatabase()
	t.Cleanup(func() {
		if err := disk.Close(); err != nil {
			t.Error(err)
		}
	})
	return &avalancheReplayWitness{
		parentRoot: common.HexToHash(parent.StateRoot),
		targetRoot: common.HexToHash(target.StateRoot),
		prestate:   make(map[common.Address]minedEVMAccount, count),
		absent:     make(map[common.Address]bool),
		before:     make(map[common.Address]VerifiedContractAccountCommitment, count),
		after:      make(map[common.Address]VerifiedContractAccountCommitment, count),
		disk:       disk,
	}
}

func (w *avalancheReplayWitness) addProofNodes(t *testing.T, raw json.RawMessage) {
	t.Helper()
	var proof struct {
		AccountProof []hexutil.Bytes
		StorageProof []struct{ Proof []hexutil.Bytes }
	}
	if err := json.Unmarshal(raw, &proof); err != nil {
		t.Fatal(err)
	}
	for _, node := range proof.AccountProof {
		rawdb.WriteLegacyTrieNode(w.disk, crypto.Keccak256Hash(node), node)
	}
	for _, slot := range proof.StorageProof {
		for _, node := range slot.Proof {
			rawdb.WriteLegacyTrieNode(w.disk, crypto.Keccak256Hash(node), node)
		}
	}
}

func (w *avalancheReplayWitness) verifyStateRoot(t *testing.T, replay *avalancheReplayState) {
	t.Helper()
	nodes := triedb.NewDatabase(w.disk, triedb.HashDefaults)
	defer func() {
		if err := nodes.Close(); err != nil {
			t.Error(err)
		}
	}()
	accounts, err := trie.New(trie.StateTrieID(w.parentRoot), nodes)
	if err != nil {
		t.Fatal("open parent account trie", err)
	}
	for address, before := range w.before {
		after := w.after[address]
		if before.Account.Exists != after.Account.Exists {
			t.Fatal("unexpected account lifecycle change", address)
		}
		if !before.Account.Exists {
			continue
		}
		held := before.Account.HeldXChainAsset
		if held == nil || after.Account.HeldXChainAsset == nil || *held != *after.Account.HeldXChainAsset {
			t.Fatal("unexpected X-Chain asset flag change", address)
		}
		key := crypto.Keccak256Hash(address[:])
		root := w.replayStorageRoot(t, nodes, key, address, before, replay)
		if root != common.HexToHash(after.Account.StorageRoot) {
			t.Fatalf("replayed storage root %s for %s differs from settled %s", root, address, after.Account.StorageRoot)
		}
		leaf := struct {
			Nonce           uint64
			Balance         *big.Int
			Root            common.Hash
			CodeHash        common.Hash
			HeldXChainAsset bool
		}{replay.GetNonce(address), replay.GetBalance(address).ToBig(), root, replay.GetCodeHash(address), *held}
		encoded, err := rlp.EncodeToBytes(leaf)
		if err != nil {
			t.Fatal(err)
		}
		if err := accounts.Update(key[:], encoded); err != nil {
			t.Fatal("update parent account trie", address, err)
		}
	}
	if got := accounts.Hash(); got != w.targetRoot {
		t.Fatalf("replayed Coreth state root %s, settled %s", got, w.targetRoot)
	}
	t.Logf("replayed Coreth state root %s", w.targetRoot)
}

func (w *avalancheReplayWitness) replayStorageRoot(t *testing.T, nodes *triedb.Database, key common.Hash, address common.Address,
	before VerifiedContractAccountCommitment, replay *avalancheReplayState) common.Hash {
	t.Helper()
	root := common.HexToHash(before.Account.StorageRoot)
	var storage *trie.Trie
	for _, binding := range before.Bindings {
		slot := common.HexToHash(binding.LogicalKey)
		value := replay.GetState(address, slot)
		if value == w.prestate[address].Storage[slot] {
			continue
		}
		if storage == nil {
			var err error
			storage, err = trie.New(trie.StorageTrieID(w.parentRoot, key, root), nodes)
			if err != nil {
				t.Fatal("open parent storage trie", address, err)
			}
		}
		path := crypto.Keccak256(common.FromHex(binding.PhysicalKey))
		if value == (common.Hash{}) {
			if err := storage.Delete(path); err != nil {
				t.Fatal("delete parent storage slot", address, slot, err)
			}
			continue
		}
		encoded, err := rlp.EncodeToBytes(common.TrimLeftZeroes(value[:]))
		if err != nil {
			t.Fatal(err)
		}
		if err := storage.Update(path, encoded); err != nil {
			t.Fatal("update parent storage slot", address, slot, err)
		}
	}
	if storage != nil {
		return storage.Hash()
	}
	return root
}

func verifyAvalancheHistoricalSystemState(t *testing.T, full json.RawMessage, parent, target ExecutionStateAnchor) {
	t.Helper()
	var block struct {
		Hash           string
		ParentHash     string
		Timestamp      hexutil.Uint64
		ExtDataHash    common.Hash
		BlockExtraData string
	}
	if err := json.Unmarshal(full, &block); err != nil || block.Hash != target.BlockHash || block.ParentHash != parent.BlockHash ||
		block.ExtDataHash != types.EmptyRootHash || block.BlockExtraData != "0x" {
		t.Fatal("unexpected block execution scope or cross-chain operations", err)
	}
	const chain = "evm:43114"
	genesis, _ := knownBodyGenesis(chain)
	source := ContractStorageSource{ChainKey: chain, GenesisHash: genesis}
	address := strings.ToLower(params.BeaconRootsAddress.Hex())
	// libevm SetBeaconBlockRoot is a no-op without the EIP-4788 contract.
	const bufferSize = 8191
	index := uint64(block.Timestamp) % bufferSize
	slots := []string{common.BigToHash(new(big.Int).SetUint64(index)).Hex(), common.BigToHash(new(big.Int).SetUint64(index + bufferSize)).Hex()}
	evidence := loadAvalancheHistoricalCapture(t, "../../../test/fixtures/native-contract-storage/testdata/avalanche-99661976-beacon-roots.json.gz")
	for name, anchor := range map[string]ExecutionStateAnchor{"parent-beacon-roots": parent, "target-beacon-roots": target} {
		pinned := map[string]any{"blockHash": anchor.BlockHash, "requireCanonical": true}
		raw := evidence.checkedResult(t, name, "eth_getProof", []any{address, slots, pinned})
		proof, err := VerifyContractAccountProof(context.Background(), source, anchor, slots, raw, 1<<20)
		if err != nil || proof.Account.Address != address || proof.Account.Exists {
			t.Fatal("unexpected EIP-4788 contract at", anchor.BlockHash, err)
		}
	}
}
