package evm

import (
	"bytes"
	"encoding/json"
	"math"
	"math/big"
	"testing"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/common/hexutil"
	"github.com/ethereum/go-ethereum/consensus/misc/eip4844"
	"github.com/ethereum/go-ethereum/core"
	"github.com/ethereum/go-ethereum/core/state"
	"github.com/ethereum/go-ethereum/core/tracing"
	"github.com/ethereum/go-ethereum/core/types"
	"github.com/ethereum/go-ethereum/core/vm"
	"github.com/ethereum/go-ethereum/params"
	"github.com/holiman/uint256"
)

type avalancheReplayState struct {
	*state.StateDB
	t        *testing.T
	accounts map[common.Address]minedEVMAccount
	absent   map[common.Address]bool
}

func (db *avalancheReplayState) account(address common.Address) {
	db.t.Helper()
	if _, ok := db.accounts[address]; !ok && !db.absent[address] {
		db.t.Fatalf("unproven pre-state account %s", address)
	}
}

func (db *avalancheReplayState) slot(address common.Address, key common.Hash) {
	db.t.Helper()
	db.account(address)
	if _, ok := db.accounts[address].Storage[key]; !ok && !db.absent[address] {
		db.t.Fatalf("unproven pre-state slot %s for %s", key, address)
	}
}

func (db *avalancheReplayState) GetBalance(address common.Address) *uint256.Int {
	db.account(address)
	return db.StateDB.GetBalance(address)
}

func (db *avalancheReplayState) AddBalance(address common.Address, value *uint256.Int, reason tracing.BalanceChangeReason) uint256.Int {
	db.account(address)
	return db.StateDB.AddBalance(address, value, reason)
}

func (db *avalancheReplayState) SubBalance(address common.Address, value *uint256.Int, reason tracing.BalanceChangeReason) uint256.Int {
	db.account(address)
	return db.StateDB.SubBalance(address, value, reason)
}

func (db *avalancheReplayState) GetNonce(address common.Address) uint64 {
	db.account(address)
	return db.StateDB.GetNonce(address)
}

func (db *avalancheReplayState) GetCodeHash(address common.Address) common.Hash {
	db.account(address)
	return db.StateDB.GetCodeHash(address)
}

func (db *avalancheReplayState) GetCode(address common.Address) []byte {
	db.account(address)
	return db.StateDB.GetCode(address)
}

func (db *avalancheReplayState) GetCodeSize(address common.Address) int {
	db.account(address)
	return db.StateDB.GetCodeSize(address)
}

func (db *avalancheReplayState) GetStateAndCommittedState(address common.Address, key common.Hash) (common.Hash, common.Hash) {
	db.slot(address, key)
	return db.StateDB.GetStateAndCommittedState(address, key)
}

func (db *avalancheReplayState) GetState(address common.Address, key common.Hash) common.Hash {
	db.slot(address, key)
	return db.StateDB.GetState(address, key)
}

func (db *avalancheReplayState) SetState(address common.Address, key, value common.Hash) common.Hash {
	db.slot(address, key)
	return db.StateDB.SetState(address, key, value)
}

func (db *avalancheReplayState) Exist(address common.Address) bool {
	db.account(address)
	return db.StateDB.Exist(address)
}

func (db *avalancheReplayState) Empty(address common.Address) bool {
	db.account(address)
	return db.StateDB.Empty(address)
}

func (db *avalancheReplayState) GetStorageRoot(address common.Address) common.Hash {
	db.t.Helper()
	db.t.Fatalf("projection has no full storage trie for %s", address)
	return common.Hash{}
}

// Coreth's ShouldRefundGas returns false after Apricot Phase 1.
func (db *avalancheReplayState) GetRefund() uint64 { return 0 }

func checkAvalancheHistoricalV3Execution(t *testing.T, full json.RawMessage, signed *types.Transaction, mined Receipt,
	accounts map[common.Address]minedEVMAccount, absent map[common.Address]bool, post map[common.Address]VerifiedContractAccountCommitment) {
	t.Helper()
	var header types.Header
	if err := json.Unmarshal(full, &header); err != nil ||
		header.ExcessBlobGas == nil || header.BaseFee == nil || header.Difficulty == nil {
		t.Fatal("missing historical block execution fields", err)
	}
	config := *params.AllDevChainProtocolChanges
	config.ChainID = big.NewInt(43114)
	config.PragueTime = nil
	config.OsakaTime = nil
	message, err := core.TransactionToMessage(signed, types.MakeSigner(&config, header.Number, header.Time), header.BaseFee)
	if err != nil {
		t.Fatal(err)
	}
	random := common.BigToHash(header.Difficulty)
	env := vm.BlockContext{
		CanTransfer: core.CanTransfer, Transfer: core.Transfer,
		GetHash: func(number uint64) common.Hash {
			t.Fatalf("unproven block hash at %d", number)
			return common.Hash{}
		},
		Coinbase: header.Coinbase, BlockNumber: header.Number, Time: header.Time,
		Difficulty: new(big.Int), BaseFee: header.BaseFee, GasLimit: header.GasLimit,
		BlobBaseFee: eip4844.CalcBlobFee(&config, &header), Random: &random,
	}
	db := &avalancheReplayState{StateDB: newTracedMinedEVMState(t, accounts), t: t, accounts: accounts, absent: absent}
	db.SetTxContext(signed.Hash(), 0)
	hooks := &tracing.Hooks{OnOpcode: func(_ uint64, opcode byte, _, _ uint64, _ tracing.OpContext, _ []byte, _ int, _ error) {
		switch vm.OpCode(opcode) {
		case vm.CREATE, vm.CREATE2, vm.SELFDESTRUCT:
			t.Fatalf("projection lacks account lifecycle state for %s", vm.OpCode(opcode))
		}
	}}
	evm := vm.NewEVM(env, db, &config, vm.Config{Tracer: hooks})
	gasPool := new(core.GasPool).AddGas(math.MaxUint64)
	var usedGas uint64
	got, err := core.ApplyTransactionWithEVM(message, gasPool, db.StateDB, header.Number, common.HexToHash(mined.BlockHash), header.Time, signed, &usedGas, evm)
	if err != nil || db.Error() != nil {
		t.Fatalf("historical swap execution: %v, state: %v", err, db.Error())
	}
	// Helicon charges at least ceil(tx gas limit / 2). This swap exceeds the floor.
	if got.GasUsed < signed.Gas()/2+signed.Gas()%2 {
		t.Fatalf("replayed gas %d below Helicon's minimum consumption", got.GasUsed)
	}
	minedGas, err := canonicalIndex(mined.GasUsed)
	if err != nil || got.GasUsed != minedGas {
		t.Fatalf("replayed gas used %d, mined %q (%v)", got.GasUsed, mined.GasUsed, err)
	}
	want, err := consensusReceipt(&mined)
	if err != nil {
		t.Fatal(err)
	}
	gotWire, gotErr := got.MarshalBinary()
	wantWire, wantErr := want.MarshalBinary()
	if gotErr != nil || wantErr != nil || !bytes.Equal(gotWire, wantWire) {
		t.Fatalf("replayed receipt differs: status %d/%d, gas %d/%d, logs %d/%d (%v, %v)",
			got.Status, want.Status, got.CumulativeGasUsed, want.CumulativeGasUsed, len(got.Logs), len(want.Logs), gotErr, wantErr)
	}
	// Coreth credits the base fee to the blackhole coinbase in addition to the tip.
	baseFeeTotal := new(big.Int).Mul(header.BaseFee, new(big.Int).SetUint64(got.GasUsed))
	baseFee, overflow := uint256.FromBig(baseFeeTotal)
	if overflow || !db.Exist(header.Coinbase) {
		t.Fatal("invalid base fee credit")
	}
	db.AddBalance(header.Coinbase, baseFee, tracing.BalanceIncreaseRewardTransactionFee)
	for address, proof := range post {
		if db.Exist(address) != proof.Account.Exists {
			t.Fatalf("replayed account %s existence differs from settled state", address)
		}
		if proof.Account.Exists {
			balance, err := hexutil.DecodeBig(proof.Account.Balance)
			if err != nil || db.GetBalance(address).CmpBig(balance) != 0 ||
				db.GetNonce(address) != proof.Account.Nonce || db.GetCodeHash(address) != common.HexToHash(proof.Account.CodeHash) {
				t.Fatalf("replayed account %s differs from settled balance, nonce or code (%v)", address, err)
			}
		}
		for _, binding := range proof.Bindings {
			value, err := proof.StorageValue(binding.LogicalKey)
			slot := common.HexToHash(binding.LogicalKey)
			if err != nil || db.GetState(address, slot) != common.HexToHash(value) {
				t.Fatalf("replayed account %s slot %s differs from settled state (%v)", address, slot, err)
			}
		}
	}
}
