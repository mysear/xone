package evm

import (
	"bytes"
	"context"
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
	"xone/chain-parser-go/internal/rpc"
)

type minedEVMAccount struct {
	Balance *hexutil.Big                `json:"balance"`
	Nonce   uint64                      `json:"nonce"`
	Code    hexutil.Bytes               `json:"code"`
	Storage map[common.Hash]common.Hash `json:"storage"`
}

func replayCurveNGMinedEVM(t *testing.T, ctx context.Context, archive, tracer *rpc.Client, block RawBlock, receipts []Receipt, mined Receipt) {
	t.Helper()
	var header types.Header
	if err := archive.Call(ctx, "eth_getBlockByHash", []any{block.Hash, false}, &header); err != nil {
		t.Fatal(err)
	}
	var wire hexutil.Bytes
	if err := archive.Call(ctx, "eth_getRawTransactionByHash", []any{mined.TxHash}, &wire); err != nil {
		t.Fatal(err)
	}
	var prestate map[common.Address]minedEVMAccount
	if err := tracer.Call(ctx, "debug_traceTransaction", []any{mined.TxHash, map[string]string{"tracer": "prestateTracer"}}, &prestate); err != nil {
		t.Fatal(err)
	}
	if len(prestate) == 0 {
		t.Fatal("missing pre-transaction trace")
	}
	db := newTracedMinedEVMState(t, prestate)
	replayMinedEthereumTransaction(t, &header, wire, db, prestate, block, receipts, mined)
}

func newTracedMinedEVMState(t *testing.T, prestate map[common.Address]minedEVMAccount) *state.StateDB {
	t.Helper()
	db := newMinedEVMState(t, types.EmptyRootHash, state.NewDatabaseForTesting())
	for address, account := range prestate {
		if account.Balance == nil {
			t.Fatalf("missing prestate balance for %s", address)
		}
		balance, overflow := uint256.FromBig((*big.Int)(account.Balance))
		if overflow || account.Balance.ToInt().Sign() < 0 {
			t.Fatalf("invalid prestate balance for %s", address)
		}
		db.SetBalance(address, balance, tracing.BalanceChangeUnspecified)
		db.SetNonce(address, account.Nonce, tracing.NonceChangeUnspecified)
		if len(account.Code) != 0 {
			db.SetCode(address, account.Code, tracing.CodeChangeUnspecified)
		}
		for slot, value := range account.Storage {
			db.SetState(address, slot, value)
		}
	}
	db.IntermediateRoot(true)
	return db
}

func newMinedEVMState(t *testing.T, root common.Hash, database state.Database) *state.StateDB {
	t.Helper()
	db, err := state.New(root, database)
	if err != nil {
		t.Fatal(err)
	}
	return db
}

// A nil prestate means db is anchored to the parent and needs the block's system calls.
func replayMinedEthereumTransaction(t *testing.T, header *types.Header, wire []byte, db *state.StateDB, prestate map[common.Address]minedEVMAccount,
	block RawBlock, receipts []Receipt, mined Receipt) {
	t.Helper()
	if header.Hash() != common.HexToHash(block.Hash) || header.ExcessBlobGas == nil || header.BaseFee == nil || header.Difficulty.Sign() != 0 {
		t.Fatal("unexpected execution header")
	}
	var tx types.Transaction
	if err := tx.UnmarshalBinary(wire); err != nil {
		t.Fatal(err)
	}
	index, err := canonicalIndex(mined.TxIndex)
	if err != nil || index >= uint64(len(receipts)) || index >= uint64(len(block.Transactions)) ||
		block.Transactions[index] != mined.TxHash || tx.Hash() != common.HexToHash(mined.TxHash) || tx.Type() != types.DynamicFeeTxType {
		t.Fatal("unexpected transaction position or identity")
	}
	var usedGas uint64
	if index > 0 {
		usedGas, err = canonicalIndex(receipts[index-1].CumulativeGasUsed)
		if err != nil || usedGas >= header.GasLimit {
			t.Fatal("invalid gas usage before transaction")
		}
	}
	gasBefore := usedGas
	chain := params.MainnetChainConfig
	message, err := core.TransactionToMessage(&tx, types.MakeSigner(chain, header.Number, header.Time), header.BaseFee)
	if err != nil {
		t.Fatal(err)
	}

	if prestate != nil && (prestate[message.From].Balance == nil || prestate[header.Coinbase].Balance == nil) {
		t.Fatal("missing pre-transaction fee accounts")
	}
	environment := vm.BlockContext{
		CanTransfer: core.CanTransfer, Transfer: core.Transfer,
		GetHash: func(number uint64) common.Hash {
			t.Fatalf("missing BLOCKHASH witness for %d", number)
			return common.Hash{}
		},
		Coinbase: header.Coinbase, BlockNumber: header.Number, Time: header.Time,
		Difficulty: header.Difficulty, BaseFee: header.BaseFee, GasLimit: header.GasLimit,
		BlobBaseFee: eip4844.CalcBlobFee(chain, header), Random: &header.MixDigest,
	}
	hooks := new(tracing.Hooks)
	if prestate != nil {
		hooks.OnOpcode = func(_ uint64, opcode byte, _, _ uint64, scope tracing.OpContext, _ []byte, _ int, err error) {
			if err != nil || (vm.OpCode(opcode) != vm.SLOAD && vm.OpCode(opcode) != vm.SSTORE) {
				return
			}
			stack := scope.StackData()
			if len(stack) == 0 {
				t.Fatal("missing storage opcode argument")
			}
			slot := common.Hash(stack[len(stack)-1].Bytes32())
			if _, present := prestate[scope.Address()].Storage[slot]; !present {
				t.Fatalf("missing prestate slot %s for %s", slot, scope.Address())
			}
		}
	}
	payerDebit, beneficiaryCredit := new(big.Int), new(big.Int)
	hooks.OnBalanceChange = func(address common.Address, before, after *big.Int, reason tracing.BalanceChangeReason) {
		switch reason {
		case tracing.BalanceDecreaseGasBuy, tracing.BalanceIncreaseGasReturn:
			if address != message.From {
				t.Fatalf("unexpected payer %s", address)
			}
			payerDebit.Add(payerDebit, new(big.Int).Sub(before, after))
		case tracing.BalanceIncreaseRewardTransactionFee:
			if address != header.Coinbase {
				t.Fatalf("unexpected fee beneficiary %s", address)
			}
			beneficiaryCredit.Add(beneficiaryCredit, new(big.Int).Sub(after, before))
		}
	}
	evm := vm.NewEVM(environment, state.NewHookedState(db, hooks), chain, vm.Config{Tracer: hooks})
	if prestate == nil {
		if index != 0 {
			t.Fatal("parent-state replay requires the first transaction in the block")
		}
		if header.ParentBeaconRoot != nil {
			core.ProcessBeaconBlockRoot(*header.ParentBeaconRoot, evm)
		}
		if chain.IsPrague(header.Number, header.Time) || chain.IsVerkle(header.Number, header.Time) {
			core.ProcessParentBlockHash(header.ParentHash, evm)
		}
		if db.Error() != nil {
			t.Fatalf("system-call state: %v", db.Error())
		}
	}
	db.SetTxContext(tx.Hash(), int(index))
	gasPool := new(core.GasPool).AddGas(header.GasLimit - gasBefore)
	replayed, err := core.ApplyTransactionWithEVM(message, gasPool, db, header.Number, header.Hash(), header.Time, &tx, &usedGas, evm)
	if err != nil || db.Error() != nil {
		t.Fatalf("replay execution: %v, state: %v", err, db.Error())
	}
	expected, err := consensusReceipt(&mined)
	if err != nil {
		t.Fatal(err)
	}
	gotWire, err := replayed.MarshalBinary()
	if err != nil {
		t.Fatal(err)
	}
	wantWire, err := expected.MarshalBinary()
	if err != nil || !bytes.Equal(gotWire, wantWire) || replayed.GasUsed != expected.CumulativeGasUsed-gasBefore {
		t.Fatalf("replayed receipt differs: gas %d, logs %d, error %v", replayed.GasUsed, len(replayed.Logs), err)
	}
	gas := new(big.Int).SetUint64(replayed.GasUsed)
	paid := new(big.Int).Mul(gas, message.GasPrice)
	burn := new(big.Int).Mul(gas, header.BaseFee)
	tip := new(big.Int).Sub(paid, burn)
	if payerDebit.Cmp(paid) != 0 || beneficiaryCredit.Cmp(tip) != 0 {
		t.Fatalf("replayed fee deltas payer %s, beneficiary %s, want %s and %s", payerDebit, beneficiaryCredit, paid, tip)
	}
	t.Logf("Geth matched receipt with %d logs and %d gas. Payer debit %s, base fee burned %s, beneficiary credit %s wei", len(replayed.Logs), replayed.GasUsed, paid, burn, tip)
}
